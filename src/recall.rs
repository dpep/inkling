//! Recall: a local index of everything Inkling has already seen, so a
//! question like "what was that PR we worked on the other day?" has
//! somewhere to look.
//!
//! It observes the observer. Readings and the `post-tool` hook write to it as
//! a side effect, and only `inkling recall` reads it: nothing that decides
//! what to watch or what to push ever does. So a write that fails is logged
//! and dropped — recall going stale never costs a reading, a hook or a push.
//!
//! Two tables and an index. `items` holds the latest of each thing seen, a
//! row per reference. `log` is append-only: transitions readings found, who
//! commented when, what a session did, and what a session wrote — the only
//! prose here, and only its own (docs/watching.md, "Recall"). `search` is a
//! trigram full-text index over titles and that prose.

use crate::domain::model::{Reference, Source, State};
use crate::domain::watch::{Axis, Event, Sighting, Standing};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Each step takes the file from the version that is its index to the next,
/// so `PRAGMA user_version` counts the steps a file has had. Append; never edit
/// a step that has shipped. A file stamped newer than this build knows is left
/// alone, as `watches.json` is (docs/watching.md, "An older build meets a newer
/// store").
const MIGRATIONS: &[&str] = &[SCHEMA, NAMES];

/// Long enough for the server and a hook to take turns; short enough that a
/// hook stuck behind a writer gives up before anyone notices.
#[cfg(not(test))]
const BUSY: Duration = Duration::from_millis(250);
/// A loaded test machine can hold a writer past 250ms, which drops a row by
/// design; tests check that writers wait, which a deferred transaction never
/// does however long the timeout.
#[cfg(test)]
const BUSY: Duration = Duration::from_secs(5);

/// How long the same action on the same thing by the same session counts as
/// one.
const REPEAT: chrono::TimeDelta = chrono::TimeDelta::hours(1);

const SCHEMA: &str = "
CREATE TABLE items (
    key        TEXT PRIMARY KEY,
    kind       TEXT NOT NULL,
    url        TEXT,
    title      TEXT NOT NULL DEFAULT '',
    state      TEXT NOT NULL DEFAULT '',
    first_seen TEXT NOT NULL,
    last_seen  TEXT NOT NULL
);
CREATE TABLE log (
    id      INTEGER PRIMARY KEY,
    key     TEXT NOT NULL,
    at      TEXT NOT NULL,
    kind    TEXT NOT NULL,
    actor   TEXT,
    session TEXT,
    what    TEXT NOT NULL DEFAULT '',
    text    TEXT,
    source  TEXT UNIQUE
);
CREATE INDEX log_key ON log (key, at);
CREATE INDEX log_at ON log (at);
CREATE VIRTUAL TABLE search USING fts5 (
    key UNINDEXED, log UNINDEXED, body, tokenize = 'trigram'
);
";

/// Each column named for what it holds: an item's upstream is its source, and
/// what makes a `log` row unique is where it came from.
const NAMES: &str = "
ALTER TABLE items RENAME COLUMN kind TO source;
ALTER TABLE log RENAME COLUMN source TO origin;
";

/// The most of a session's text kept: more than any description needs, and
/// short enough that a pasted log can't hold the write lock long enough to
/// starve the other writers.
const TEXT: usize = 64 * 1024;

/// What a `log` row is.
mod kind {
    /// A transition a reading found.
    pub const EVENT: &str = "event";
    /// Somebody commented, replied, posted, merged or moved it: who and
    /// when, never what they wrote.
    pub const REMARK: &str = "remark";
    /// Something a session did: opened, pushed, merged, viewed.
    pub const DID: &str = "did";
    /// Something a session wrote, with its text.
    pub const SAID: &str = "said";
}

/// Something the `post-tool` hook saw a session do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    Did {
        reference: Reference,
        action: String,
    },
    Said {
        reference: Reference,
        action: String,
        /// What the session called it, when the words had a title: the
        /// item's title until a reading says otherwise.
        title: Option<String>,
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct Recall {
    path: PathBuf,
}

impl Recall {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open for writing, creating the file `0600` the first time: it holds
    /// what a session wrote, which is nobody else's business.
    fn open(&self) -> Result<Connection, String> {
        if !self.existing()? {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            create_private(&self.path).map_err(|e| e.to_string())?;
        } else if let Some(error) = self.read_only() {
            // Before SQLite opens it: it would create the sidecars with the
            // file's mode, and they would stay read-only once it was fixed.
            return Err(error);
        }
        let mut connection = Connection::open(&self.path).map_err(|e| e.to_string())?;
        connection.busy_timeout(BUSY).map_err(|e| e.to_string())?;
        migrate(&mut connection, MIGRATIONS)?;
        Ok(connection)
    }

    /// Open for reading: a read never creates or converts a file. `None` when
    /// there is no index yet — no file, or one no build of Inkling has
    /// written. An older index it can write is migrated first, since reads
    /// are written against this build's columns and a quiet poll may not
    /// write for hours.
    fn open_read(&self) -> Result<Option<Connection>, String> {
        if !self.existing()? {
            return Ok(None);
        }
        // A file this process can't write gets no sidecars either: SQLite
        // would create them with the file's mode, and they would stay
        // read-only after the file's permissions were fixed. A read-only
        // sidecar would fail the read, or be deleted by it. Reading it
        // immutable skips any frames still in `-wal`, which only another
        // user's writer leaves beside a read-only `-shm`.
        let immutable = self.read_only().is_some();
        let (connection, version) = match read_only(&self.path, immutable) {
            Err(rusqlite::Error::SqliteFailure(ref e, _))
                if e.extended_code == rusqlite::ffi::SQLITE_READONLY_DIRECTORY =>
            {
                read_only(&self.path, true)
            }
            other => other,
        }
        .map_err(|e| self.unreadable(e))?;
        match version {
            0 => Ok(None),
            v if v > MIGRATIONS.len() as i64 => Err(too_new(&self.path, v)),
            v if v < MIGRATIONS.len() as i64 && !immutable => {
                drop(connection);
                self.open().map(Some)
            }
            v if v < MIGRATIONS.len() as i64 => {
                let path = self.path.display();
                Err(format!(
                    "the recall index {path} is from an older version of Inkling ({v}) and can't \
                     be written to upgrade it; make it writable, or delete {path}* to start over"
                ))
            }
            _ => Ok(Some(connection)),
        }
    }

    /// A read that failed, named with the way out: nothing here is anybody's
    /// only copy.
    fn unreadable(&self, error: rusqlite::Error) -> String {
        let path = self.path.display();
        format!(
            "can't read the recall index {path}: {error}; it holds only what Inkling has seen — \
             delete {path}* to start over"
        )
    }

    /// What one poll read: every reference's title and standing, baselines
    /// included — a first reading tells nothing but is still worth finding —
    /// plus who commented when and the transitions it produced.
    pub fn readings(
        &self,
        at: DateTime<Utc>,
        sightings: &[(Reference, Sighting)],
        events: &[Event],
    ) {
        if sightings.is_empty() && events.is_empty() {
            return;
        }
        self.write("readings", |tx| {
            for (reference, sighting) in sightings {
                upsert(
                    tx,
                    reference,
                    Some(&sighting.title),
                    Some(&state(&sighting.standing)),
                    at,
                )?;
                let key = reference.key();
                for remark in sighting.discussion.iter().flat_map(|d| &d.remarks) {
                    let what = match (remark.approval, remark.lines, remark.body) {
                        (true, _, _) => "approved",
                        (false, 0, _) => "commented",
                        (false, _, _) => "reviewed",
                    };
                    let origin = format!("{key}#{}", remark.id);
                    actor(tx, &key, Some(remark.at), &remark.by, what, &origin)?;
                }
                let (posts, what) = match &sighting.standing {
                    Standing::Message { replies, .. } => (Some(replies), "replied"),
                    Standing::Channel { arrived, .. } => (Some(arrived), "posted"),
                    Standing::GitHub { .. }
                    | Standing::JiraIssue { .. }
                    | Standing::Texts { .. }
                    | Standing::Mail { .. } => (None, ""),
                };
                for (ts, user) in posts.into_iter().flatten() {
                    let by = sighting.by.names.get(user).unwrap_or(user);
                    let at = Some(slack_time(ts).unwrap_or(at));
                    actor(
                        tx,
                        &key,
                        at,
                        &format!("@{by}"),
                        what,
                        &format!("{key}#{ts}"),
                    )?;
                }
                // Who merged or toggled draft, dated by the provider, else by
                // the transition when this reading found one.
                let moved = |to: &dyn Fn(&Event) -> bool| {
                    events
                        .iter()
                        .find(|e| e.reference == *reference && e.axis == Axis::State && to(e))
                        .map(|e| e.at)
                };
                if let Some(by) = &sighting.by.merged {
                    let at = sighting
                        .by
                        .merged_at
                        .or_else(|| moved(&|e| e.to == "merged"));
                    actor(tx, &key, at, by, "merged", &format!("{key}#merged"))?;
                }
                if let Some(by) = &sighting.by.draft {
                    let what = match &sighting.standing {
                        Standing::GitHub {
                            state: State::Draft,
                            ..
                        } => "drafted",
                        _ => "readied",
                    };
                    let at = sighting
                        .by
                        .draft_at
                        .or_else(|| moved(&|e| e.to == "draft" || e.from == "draft"));
                    actor(tx, &key, at, by, what, &format!("{key}#draft:{by}"))?;
                }
            }
            for event in events {
                upsert(tx, &event.reference, Some(&event.title), None, event.at)?;
                tx.execute(
                    "INSERT INTO log (key, at, kind, what, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        event.reference.key(),
                        stamp(event.at),
                        kind::EVENT,
                        format!("{}: {} → {}", event.axis.as_str(), event.from, event.to),
                        event.detail,
                    ],
                )?;
                if let Some(detail) = &event.detail {
                    index(
                        tx,
                        &event.reference.key(),
                        Some(tx.last_insert_rowid()),
                        detail,
                    )?;
                }
            }
            Ok(())
        });
    }

    /// What the hook saw `session` do at `at`.
    pub fn notes(&self, at: DateTime<Utc>, session: &str, notes: &[Note]) {
        if notes.is_empty() {
            return;
        }
        self.write("notes", |tx| {
            for note in notes {
                let (reference, action, title, text, kind) = match note {
                    Note::Did { reference, action } => (reference, action, None, None, kind::DID),
                    Note::Said {
                        reference,
                        action,
                        title,
                        text,
                    } => (
                        reference,
                        action,
                        title.as_deref(),
                        Some(capped(text)),
                        kind::SAID,
                    ),
                };
                // A reading's title wins: it is what the thing is called now.
                let untitled = title.filter(|_| !titled(tx, reference).unwrap_or(true));
                upsert(tx, reference, untitled, None, at)?;
                // The same thing done again within the hour is one row: a
                // `gh pr view` in a loop is not a dozen things done.
                let written = tx.execute(
                    "INSERT INTO log (key, at, kind, session, what, text)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6
                     WHERE ?6 IS NOT NULL OR NOT EXISTS (
                         SELECT 1 FROM log WHERE key = ?1 AND kind = ?3
                         AND session = ?4 AND what = ?5 AND at > ?7)",
                    params![
                        reference.key(),
                        stamp(at),
                        kind,
                        session,
                        action,
                        text,
                        stamp(at - REPEAT),
                    ],
                )?;
                if let Some(text) = text.filter(|_| written > 0) {
                    index(tx, &reference.key(), Some(tx.last_insert_rowid()), text)?;
                }
            }
            Ok(())
        });
    }

    /// One transaction, its failure logged and dropped.
    fn write(
        &self,
        what: &str,
        change: impl FnOnce(&rusqlite::Transaction) -> rusqlite::Result<()>,
    ) {
        let started = std::time::Instant::now();
        let written = self.open().and_then(|mut connection| {
            // IMMEDIATE, not the default DEFERRED: these read before they
            // write, and a deferred read can't wait to become a write — it
            // fails at once when another process wrote in between, skipping
            // the busy timeout. Measured: four writers lost 659 of 801 rows.
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            change(&tx).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        });
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match written {
            Ok(()) => tracing::debug!(what, elapsed_ms, "recall written"),
            Err(error) => tracing::warn!(what, %error, elapsed_ms, "could not write recall"),
        }
    }

    /// How big the index is, for `inkling status`. `None` before the first
    /// write.
    pub fn summary(&self) -> Result<Option<Summary>, String> {
        let Some(connection) = self.open_read()? else {
            return Ok(None);
        };
        let count = |sql: &str| -> Result<u64, String> {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .map(|n| n as u64)
                .map_err(|e| self.unreadable(e))
        };
        let since = connection
            .query_row("SELECT min(first_seen) FROM items", [], |row| text(row, 0))
            .map_err(|e| self.unreadable(e))?;
        // A comment's time is when it was made, never later than the write
        // that logged it; everything else is stamped when written.
        let last_written = connection
            .query_row(
                "SELECT max((SELECT max(at) FROM log), (SELECT max(last_seen) FROM items))",
                [],
                |row| text(row, 0),
            )
            .map_err(|e| self.unreadable(e))?;
        let bytes = ["", "-wal", "-shm"]
            .iter()
            .filter_map(|suffix| {
                let mut path = self.path.clone().into_os_string();
                path.push(suffix);
                std::fs::metadata(path).ok()
            })
            .map(|m| m.len())
            .sum();
        Ok(Some(Summary {
            items: count("SELECT count(*) FROM items")?,
            written: count(&format!(
                "SELECT count(*) FROM log WHERE kind = '{}'",
                kind::SAID
            ))?,
            since,
            last_written,
            bytes,
            unwritable: self.unwritable(),
        }))
    }

    /// Why a write would fail now, if it would. A write only logs its
    /// failure, so without this nobody would see an index that stopped
    /// filling.
    fn unwritable(&self) -> Option<String> {
        if let Some(error) = self.read_only() {
            return Some(error);
        }
        let probe = || -> rusqlite::Result<()> {
            let connection = Connection::open_with_flags(
                &self.path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?;
            connection.busy_timeout(BUSY)?;
            connection.execute_batch("BEGIN IMMEDIATE")?;
            // A write of its own, rolled back: taking the lock alone succeeds
            // on a read-only file in WAL mode.
            let wrote = connection
                .prepare("SELECT 1 FROM items, log, search LIMIT 0")
                .map(drop)
                .and_then(|()| connection.execute_batch("CREATE TABLE probe (x)"));
            connection.execute_batch("ROLLBACK")?;
            wrote
        };
        match probe() {
            Ok(()) => None,
            // Somebody else is writing it, so it can be written.
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => None,
            Err(e) => Some(e.to_string()),
        }
    }

    /// Why a first write couldn't create the index, before there is one:
    /// until then, "empty" would promise it fills.
    pub fn uncreatable(&self) -> Option<String> {
        if self.path.exists() {
            return None;
        }
        // SQLite creates a dangling link's target.
        let target = match std::fs::read_link(&self.path) {
            Ok(target) => self.path.parent().unwrap_or(Path::new("")).join(target),
            Err(_) => self.path.clone(),
        };
        // A missing directory is created first, so the one that counts is
        // the nearest that exists.
        let dir = target
            .ancestors()
            .skip(1)
            .map(|d| {
                if d.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    d
                }
            })
            .find(|d| d.is_dir())?;
        (!can_create_in(dir)).then(|| {
            format!(
                "{} isn't writable, so the index can't be created",
                dir.display()
            )
        })
    }

    /// Whether the index exists, refusing something there that isn't a file:
    /// opening a FIFO would wait forever.
    fn existing(&self) -> Result<bool, String> {
        match std::fs::metadata(&self.path) {
            Ok(m) if m.is_file() => Ok(true),
            Ok(_) => Err(format!(
                "the recall index {} isn't a regular file; move it aside",
                self.path.display()
            )),
            Err(_) => Ok(false),
        }
    }

    /// The index or a sidecar of it this process can't write, named with the
    /// way out.
    fn read_only(&self) -> Option<String> {
        let path = self.path.display();
        ["", "-wal", "-shm"]
            .iter()
            .map(|suffix| PathBuf::from(format!("{path}{suffix}")))
            .find(|file| file.is_file() && !writable(file))
            .map(|file| {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                format!("{name} is read-only; make it writable, or delete {path}* to start over")
            })
    }

    /// Everything matching `query`, best first.
    pub fn search(&self, query: &Query) -> Result<Vec<Hit>, String> {
        let Some(connection) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let session = match &query.session {
            Some(prefix) => Some(session(&connection, prefix).map_err(|e| self.unreadable(e))??),
            None => None,
        };
        let query = Query {
            session,
            ..query.clone()
        };
        search(&connection, &query).map_err(|e| self.unreadable(e))
    }
}

/// Whether this process may write `path`, asked without changing it.
fn writable(path: &Path) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

/// The one session id starting with `prefix`, or `prefix` itself when none
/// does. Refused when it starts more than one: merging two sessions' work
/// silently would answer a question nobody asked.
fn session(connection: &Connection, prefix: &str) -> rusqlite::Result<Result<String, String>> {
    let mut statement = connection.prepare(
        "SELECT DISTINCT session FROM log WHERE session LIKE ?1 ESCAPE '\\' ORDER BY session",
    )?;
    let ids = statement
        .query_map([format!("{}%", like(prefix))], |row| {
            text(row, 0).map(Option::unwrap_or_default)
        })?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(match ids.as_slice() {
        [] => Ok(prefix.to_string()),
        [id] => Ok(id.clone()),
        ids => {
            let shown = 8.max(prefix.chars().count() + 4);
            let short: Vec<String> = ids
                .iter()
                .map(|id| id.chars().take(shown).collect())
                .collect();
            Err(format!(
                "--session {prefix} starts {} sessions: {}; give more of the id",
                ids.len(),
                short.join(", ")
            ))
        }
    })
}

/// A read-only connection and the file's version. `immutable` reads a WAL
/// file whose `-shm` can't be created — in a directory nobody can write, so
/// nobody is writing — at the cost of anything left in its `-wal`.
fn read_only(path: &Path, immutable: bool) -> rusqlite::Result<(Connection, i64)> {
    use rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let mut uri = String::from("file:");
    for c in path.to_string_lossy().chars() {
        match c {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            c => uri.push(c),
        }
    }
    if immutable {
        uri.push_str("?immutable=1");
    }
    let connection = Connection::open_with_flags(uri, flags)?;
    connection.busy_timeout(BUSY)?;
    let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok((connection, version))
}

/// Bring the file up to the end of `ladder`, or refuse one already past it.
fn migrate(connection: &mut Connection, ladder: &[&str]) -> Result<(), String> {
    let latest = ladder.len() as i64;
    if newer(connection, latest)? == latest {
        return Ok(());
    }
    // Persistent once set, and it ignores the busy timeout: when two
    // processes create the file together, whichever wins sets it.
    let _ = connection.execute_batch("PRAGMA journal_mode = WAL");
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    // Read again under the lock: another process may have just migrated it.
    let from = newer(&tx, latest)?;
    for step in &ladder[from as usize..] {
        tx.execute_batch(step).map_err(|e| e.to_string())?;
    }
    tx.pragma_update(None, "user_version", latest)
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

/// The file's version, refused when it is past `latest`.
fn newer(connection: &Connection, latest: i64) -> Result<i64, String> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    match version > latest {
        true => Err(too_new(
            Path::new(connection.path().unwrap_or("recall.db")),
            version,
        )),
        false => Ok(version),
    }
}

fn too_new(path: &Path, version: i64) -> String {
    format!(
        "the recall index {} was written by a newer version of Inkling ({version}); leaving it alone",
        path.display()
    )
}

/// At most `TEXT` bytes of `text`, cut on a character.
fn capped(text: &str) -> &str {
    let mut end = text.len().min(TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A file only its owner can read or write.
fn create_private(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Who did something to an item, logged once per `origin`. With no `at`, it
/// is dated no later than what the item already shows: a first reading of a
/// pull request merged a year ago mustn't make it recent.
fn actor(
    tx: &rusqlite::Transaction,
    key: &str,
    at: Option<DateTime<Utc>>,
    by: &str,
    what: &str,
    origin: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO log (key, at, kind, actor, what, origin)
         VALUES (?1, coalesce(?2, (SELECT max(at) FROM log WHERE key = ?1),
                                 (SELECT first_seen FROM items WHERE key = ?1)),
                 ?3, ?4, ?5, ?6)",
        params![key, at.map(stamp), kind::REMARK, by, what, origin],
    )?;
    Ok(())
}

/// Whether an item already has a title.
fn titled(tx: &rusqlite::Transaction, reference: &Reference) -> rusqlite::Result<bool> {
    let title: Option<String> = tx
        .query_row(
            "SELECT title FROM items WHERE key = ?1",
            [reference.key()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(title.is_some_and(|t| !t.is_empty()))
}

/// Insert or refresh an item. A title that changed is re-indexed.
fn upsert(
    tx: &rusqlite::Transaction,
    reference: &Reference,
    title: Option<&str>,
    state: Option<&str>,
    at: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let key = reference.key();
    let title = title.filter(|t| !t.is_empty());
    let before: Option<String> = tx
        .query_row("SELECT title FROM items WHERE key = ?1", [&key], |row| {
            row.get(0)
        })
        .optional()?;
    tx.execute(
        "INSERT INTO items (key, source, url, title, state, first_seen, last_seen)
         VALUES (?1, ?2, ?3, coalesce(?4, ''), coalesce(?5, ''), ?6, ?6)
         ON CONFLICT (key) DO UPDATE SET
             title = coalesce(?4, title),
             state = coalesce(?5, state),
             last_seen = max(last_seen, ?6)
         WHERE items.title IS NOT coalesce(?4, items.title)
            OR items.state IS NOT coalesce(?5, items.state)",
        params![
            key,
            reference.source().as_str(),
            url(reference),
            title,
            state,
            stamp(at)
        ],
    )?;
    if before.is_none() || title.is_some_and(|t| Some(t) != before.as_deref()) {
        tx.execute("DELETE FROM search WHERE key = ?1 AND log IS NULL", [&key])?;
        let shown = reference.to_string();
        let body = match title {
            Some(title) => format!("{title}\n{shown}"),
            None => shown,
        };
        index(tx, &key, None, &body)?;
    }
    Ok(())
}

fn index(
    tx: &rusqlite::Transaction,
    key: &str,
    log: Option<i64>,
    body: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO search (key, log, body) VALUES (?1, ?2, ?3)",
        params![key, log, body],
    )?;
    Ok(())
}

/// Every upstream an item can come from, as `--source` names them.
pub const SOURCES: &[&str] = &[
    Source::GitHub.as_str(),
    Source::Jira.as_str(),
    Source::Slack.as_str(),
    Source::Texts.as_str(),
    Source::Mail.as_str(),
];

/// Where to open it, when that can be said without asking anyone. Jira and
/// Slack links need a site or workspace Inkling doesn't keep.
fn url(reference: &Reference) -> Option<String> {
    match reference {
        Reference::GitHub {
            host,
            owner,
            repo,
            number,
        } => Some(format!("https://{host}/{owner}/{repo}/pull/{number}")),
        Reference::JiraIssue { .. }
        | Reference::SlackMessage { .. }
        | Reference::SlackChannel { .. }
        | Reference::Texts { .. }
        | Reference::AllTexts { .. }
        | Reference::Mail { .. }
        | Reference::SlackInbox { .. } => None,
    }
}

/// A standing in a few words.
fn state(standing: &Standing) -> String {
    match standing {
        Standing::GitHub { state, checks, .. } => match checks {
            Some(checks) => format!("{state}, checks {}", format!("{checks:?}").to_lowercase()),
            None => state.to_string(),
        },
        Standing::JiraIssue { status, .. } => status.clone(),
        Standing::Message { replies, .. } => match replies.len() {
            1 => "1 reply".into(),
            n => format!("{n} replies"),
        },
        Standing::Channel { count, .. }
        | Standing::Texts { count, .. }
        | Standing::Mail { count, .. } => {
            format!("{count} new since watched")
        }
    }
}

/// Times as text that sorts: every one in UTC, to the second.
fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn slack_time(ts: &str) -> Option<DateTime<Utc>> {
    let seconds = ts.split('.').next()?.parse().ok()?;
    DateTime::from_timestamp(seconds, 0)
}

/// How much the index holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub items: u64,
    /// `log` rows of what sessions wrote.
    pub written: u64,
    /// The first item's first sighting.
    pub since: Option<String>,
    /// About when anything was last written: a hook or server that stopped
    /// writing shows here.
    pub last_written: Option<String>,
    /// On disk, write-ahead log and its index included.
    pub bytes: u64,
    /// Why a write would fail, when one would.
    pub unwritable: Option<String>,
}

/// What to look for. Every field narrows; none given lists by time.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub words: Vec<String>,
    /// Keys to match whole, so one isn't also every longer number's.
    pub links: Vec<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub who: Option<String>,
    pub source: Option<String>,
    /// Only what some session did or wrote something on.
    pub mine: bool,
    /// Only what this session did or wrote something on. A prefix will do,
    /// so long as only one session starts that way.
    pub session: Option<String>,
    pub limit: usize,
}

/// One thing recalled.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Hit {
    pub reference: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub title: String,
    pub state: String,
    pub first_seen: String,
    /// The latest anything happened to it that recall knows of.
    pub last_activity: String,
    /// Who commented, replied, approved or moved it.
    pub people: Vec<String>,
    /// What a session did with it: opened, pushed, wrote.
    pub did: Vec<String>,
    /// The sessions that did it.
    pub sessions: Vec<String>,
    /// Where the words matched.
    pub excerpts: Vec<Excerpt>,
}

/// Where words matched, and what that text is: a title is the thing's name,
/// a session's words are what it wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Excerpt {
    pub field: Field,
    /// The match in `[brackets]`, a few words either side.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Title,
    /// What a session wrote.
    Wrote,
    /// The reference itself: a repository, an issue key, a channel.
    Key,
    /// A transition's detail.
    Event,
}

impl Field {
    pub fn as_str(self) -> &'static str {
        match self {
            Field::Title => "title",
            Field::Wrote => "wrote",
            Field::Key => "key",
            Field::Event => "event",
        }
    }
}

/// How many excerpts a hit carries.
const EXCERPTS: usize = 3;

/// Whether this process may create a file in `dir`, asked without making one.
fn can_create_in(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(dir) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `dir` is a NUL-terminated string that outlives the call, which
    // only reads it.
    unsafe { libc::access(dir.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// How many people and actions a hit names before it stops.
const NAMED: usize = 8;

fn search(connection: &Connection, query: &Query) -> rusqlite::Result<Vec<Hit>> {
    // Which items the words matched, how well, and where. Lower rank is better.
    let matched = match query.words.is_empty() && query.links.is_empty() {
        true => None,
        false => {
            let mut matched = matching(connection, &query.words)?;
            // First: a link names one thing, where a word may be anywhere.
            for link in &query.links {
                let (rank, excerpts) = matched.entry(link.clone()).or_default();
                *rank = f64::NEG_INFINITY;
                let text = format!("[{link}]");
                excerpts.insert(
                    0,
                    Excerpt {
                        field: Field::Key,
                        text,
                    },
                );
                excerpts.truncate(EXCERPTS);
            }
            Some(matched)
        }
    };

    // Activity is what happened, not when it was read: a watch polled every
    // minute while nothing moves didn't happen yesterday, and a PR first read
    // today whose last comment is a year old didn't happen today. Only
    // something with no history at all falls back to when it was first seen.
    let mut sql = String::from(
        "SELECT key, source, url, title, state, first_seen,
                coalesce((SELECT max(at) FROM log WHERE log.key = items.key), first_seen)
         FROM items WHERE 1",
    );
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    // Each argument once, by number, so a clause can use it twice.
    let mut bind = |value: String| {
        args.push(value.into());
        format!("?{}", args.len())
    };
    if let Some(source) = &query.source {
        sql.push_str(&format!(" AND source = {}", bind(source.clone())));
    }
    // Rows a time window keeps: the empty string when there is no window.
    let mut within = String::new();
    if query.since.is_some() || query.until.is_some() {
        let s = bind(query.since.map(stamp).unwrap_or_default());
        let u = bind(query.until.map(stamp).unwrap_or_else(|| "9999".into()));
        within = format!(" AND at >= {s} AND at < {u}");
        sql.push_str(&format!(
            " AND ((first_seen >= {s} AND first_seen < {u}
                    AND NOT EXISTS (SELECT 1 FROM log WHERE log.key = items.key))
                   OR EXISTS (SELECT 1 FROM log WHERE log.key = items.key{within}))"
        ));
    }
    if let Some(who) = &query.who {
        // Only actors: a transition's text is a check name or an emoji as
        // often as a person. Within the window too, like --mine.
        let pattern = bind(format!("%{}%", like(who.trim_start_matches('@'))));
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM log WHERE log.key = items.key{within}
                          AND actor LIKE {pattern} ESCAPE '\\')"
        ));
    }
    // "What were we working on yesterday" means what a session did
    // yesterday, not what it touched once and is still watched.
    if let Some(session) = &query.session {
        let session = bind(session.clone());
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM log WHERE log.key = items.key
                          AND session = {session}{within})"
        ));
    } else if query.mine {
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM log WHERE log.key = items.key
                          AND session IS NOT NULL{within})"
        ));
    }

    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(args), |row| {
        let field = |i| text(row, i).map(Option::unwrap_or_default);
        Ok(Hit {
            reference: field(0)?,
            source: field(1)?,
            url: text(row, 2)?,
            title: field(3)?,
            state: field(4)?,
            first_seen: field(5)?,
            last_activity: field(6)?,
            people: Vec::new(),
            did: Vec::new(),
            sessions: Vec::new(),
            excerpts: Vec::new(),
        })
    })?;
    let mut hits: Vec<(f64, Hit)> = Vec::new();
    for hit in rows {
        let mut hit = hit?;
        let rank = match &matched {
            None => 0.0,
            Some(matched) => match matched.get(&hit.reference) {
                None => continue,
                Some((rank, excerpts)) => {
                    hit.excerpts = excerpts.clone();
                    *rank
                }
            },
        };
        hits.push((rank, hit));
    }
    hits.sort_by(|(a, x), (b, y)| {
        a.partial_cmp(b)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| y.last_activity.cmp(&x.last_activity))
    });
    hits.truncate(query.limit);

    // With --session, what a hit says was done is what that session did.
    let session = query.session.as_deref();
    let mut out = Vec::with_capacity(hits.len());
    for (_, mut hit) in hits {
        let key = hit.reference.as_str();
        hit.people = column(
            connection,
            "SELECT actor FROM log WHERE key = ?1 AND actor IS NOT NULL
             GROUP BY actor ORDER BY max(at) DESC LIMIT ?2",
            params![key, NAMED as i64],
        )?;
        hit.did = column(
            connection,
            "SELECT what FROM log WHERE key = ?1 AND session = coalesce(?3, session)
             GROUP BY what ORDER BY min(at) LIMIT ?2",
            params![key, NAMED as i64, session],
        )?;
        hit.sessions = column(
            connection,
            "SELECT session FROM log WHERE key = ?1 AND session = coalesce(?3, session)
             GROUP BY session ORDER BY max(at) DESC LIMIT ?2",
            params![key, NAMED as i64, session],
        )?;
        out.push(hit);
    }
    Ok(out)
}

/// `text` as a literal inside a `LIKE … ESCAPE '\'` pattern.
fn like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn column(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare_cached(sql)?;
    let rows = statement.query_map(params, |row| text(row, 0).map(Option::unwrap_or_default))?;
    rows.collect()
}

/// A column as text, bytes that aren't UTF-8 replaced rather than failing
/// the whole query over one damaged row.
fn text(row: &rusqlite::Row, i: usize) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(i)? {
        ValueRef::Null => None,
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        ValueRef::Integer(n) => Some(n.to_string()),
        ValueRef::Real(n) => Some(n.to_string()),
    })
}

/// For each item the words matched: its best rank and up to `EXCERPTS`
/// excerpts. Any word may match — Claude judges relevance on what comes back,
/// and bm25 already puts an item matching all of them first.
///
/// The trigram index can't look up fewer than three characters, so a shorter
/// word is matched with `LIKE` instead, and ranks after every indexed match.
fn matching(
    connection: &Connection,
    words: &[String],
) -> rusqlite::Result<BTreeMap<String, (f64, Vec<Excerpt>)>> {
    let mut found: BTreeMap<String, (f64, Vec<Excerpt>)> = BTreeMap::new();
    let mut keep = |key: String, rank: f64, excerpt: Excerpt| {
        let entry = found.entry(key).or_insert((rank, Vec::new()));
        entry.0 = entry.0.min(rank);
        if entry.1.len() < EXCERPTS && !entry.1.iter().any(|e| e.text == excerpt.text) {
            entry.1.push(excerpt);
        }
    };
    let (long, short): (Vec<&String>, Vec<&String>) = words
        .iter()
        .filter(|word| !word.trim().is_empty())
        .partition(|word| word.chars().count() >= 3);
    if !long.is_empty() {
        let expression = long
            .iter()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut statement = connection.prepare(
            "SELECT search.key, search.rank, search.body, log.kind
             FROM search LEFT JOIN log ON log.id = search.log
             WHERE search MATCH ?1 ORDER BY search.rank",
        )?;
        let rows = statement.query_map([expression], |row| {
            Ok((
                text(row, 0)?.unwrap_or_default(),
                row.get::<_, f64>(1)?,
                text(row, 2)?.unwrap_or_default(),
                text(row, 3)?,
            ))
        })?;
        for row in rows {
            let (key, rank, body, kind) = row?;
            keep(key, rank, excerpt(&body, kind.as_deref(), &long));
        }
    }
    for word in short {
        let mut statement = connection.prepare(
            "SELECT search.key, search.body, log.kind
             FROM search LEFT JOIN log ON log.id = search.log
             WHERE search.body LIKE ?1 ESCAPE '\\'",
        )?;
        let rows = statement.query_map([format!("%{}%", like(word))], |row| {
            Ok((
                text(row, 0)?.unwrap_or_default(),
                text(row, 1)?.unwrap_or_default(),
                text(row, 2)?,
            ))
        })?;
        for row in rows {
            let (key, body, kind) = row?;
            keep(key, 0.0, excerpt(&body, kind.as_deref(), &[word]));
        }
    }
    Ok(found)
}

/// The excerpt of an indexed `body` around the first of `words` it holds.
/// `kind` is the log row's, or `None` for an item's own row: its title, then
/// its reference on the last line.
///
/// `snippet` counts trigrams, not words, so its excerpts are a dozen
/// characters: cut them here instead.
fn excerpt(body: &str, kind: Option<&str>, words: &[&String]) -> Excerpt {
    let first = |text: &str| {
        let lower = text.to_lowercase();
        words
            .iter()
            .find(|word| lower.contains(&word.to_lowercase()))
            .map(|word| word.as_str())
    };
    let (field, part) = match kind {
        Some(kind::EVENT) => (Field::Event, body),
        Some(_) => (Field::Wrote, body),
        None => match body.rsplit_once('\n') {
            Some((title, _)) if first(title).is_some() => (Field::Title, title),
            Some((_, key)) => (Field::Key, key),
            None => (Field::Key, body),
        },
    };
    Excerpt {
        field,
        text: around(part, first(part).unwrap_or("")),
    }
}

/// Six words either side of the first place `word` occurs, the match in
/// `[brackets]`, on one line.
fn around(body: &str, word: &str) -> String {
    const WORDS: usize = 6;
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = body.to_lowercase();
    let needle = word.to_lowercase();
    // Lowercasing can change byte lengths (`K`, the Kelvin sign, is three
    // bytes that lowercase to one), and then offsets found in `lower` don't
    // carry over to `body`. Use them only where they land on characters.
    let found = (!needle.is_empty() && lower.len() == body.len())
        .then(|| lower.find(&needle))
        .flatten()
        .map(|at| (at, at + needle.len()))
        .filter(|&(at, end)| body.is_char_boundary(at) && body.is_char_boundary(end));
    let Some((at, end)) = found else {
        let words: Vec<&str> = body.split_whitespace().collect();
        let more = if words.len() > 2 * WORDS { "…" } else { "" };
        return format!("{}{more}", words[..words.len().min(2 * WORDS)].join(" "));
    };
    let (before, after) = (&body[..at], &body[end..]);
    let start = before
        .char_indices()
        .rev()
        .filter(|(_, c)| c.is_whitespace())
        .nth(WORDS)
        .map_or(0, |(i, c)| i + c.len_utf8());
    let stop = after
        .char_indices()
        .filter(|(_, c)| c.is_whitespace())
        .nth(WORDS)
        .map_or(after.len(), |(i, _)| i);
    format!(
        "{}{}[{}]{}{}",
        if start > 0 { "…" } else { "" },
        flat_edge(&before[start..], &flat),
        &body[at..end],
        flat_edge(&after[..stop], &flat),
        if stop < after.len() { "…" } else { "" },
    )
}

/// `text` on one line, keeping a single space at either edge it had one.
fn flat_edge(text: &str, flat: &dyn Fn(&str) -> String) -> String {
    let lead = if text.starts_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    let tail = if text.ends_with(char::is_whitespace) && !text.trim().is_empty() {
        " "
    } else {
        ""
    };
    match flat(text) {
        inner if inner.is_empty() => lead.to_string(),
        inner => format!("{lead}{inner}{tail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::watch::{Discussion, Remark, Transition};
    use crate::testing::TempDir;

    fn scratch() -> (TempDir, Recall) {
        let dir = TempDir::new("recall");
        let recall = Recall::new(dir.path().join("recall.db"));
        (dir, recall)
    }

    fn pr(number: u64) -> Reference {
        Reference::github("github.com", "dpep", "inkling", number)
    }

    fn sighting(title: &str, state: State) -> Sighting {
        Sighting::new(
            Standing::GitHub {
                state,
                checks: None,
                comments: None,
            },
            title,
        )
    }

    fn ago(hours: i64) -> DateTime<Utc> {
        Utc::now() - chrono::TimeDelta::hours(hours)
    }

    fn query(words: &[&str]) -> Query {
        Query {
            words: words.iter().map(|w| w.to_string()).collect(),
            limit: 50,
            ..Query::default()
        }
    }

    fn keys(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.reference.as_str()).collect()
    }

    fn excerpts(hit: &Hit) -> Vec<(Field, &str)> {
        hit.excerpts
            .iter()
            .map(|e| (e.field, e.text.as_str()))
            .collect()
    }

    #[test]
    fn an_excerpt_says_which_field_matched() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[(pr(1), sighting("Speed up the build", State::Open))],
            &[event(pr(1), "lint failed on rustfmt")],
        );
        recall.notes(
            Utc::now(),
            "s",
            &[Note::Said {
                reference: pr(1),
                action: "wrote".into(),
                title: None,
                text: "Speed up the build by caching".into(),
            }],
        );
        let hits = recall
            .search(&query(&["inkling", "rustfmt", "caching"]))
            .unwrap();
        let mut found = excerpts(&hits[0]);
        found.sort_by_key(|(_, text)| *text);
        assert_eq!(
            found,
            vec![
                (Field::Wrote, "Speed up the build by [caching]"),
                (Field::Key, "github.com/dpep/[inkling]#1"),
                (Field::Event, "lint failed on [rustfmt]"),
            ]
        );
        let json = serde_json::to_value(&hits[0].excerpts[0]).unwrap();
        assert!(
            json["field"].is_string() && json["text"].is_string(),
            "{json}"
        );
    }

    #[test]
    fn the_bundled_sqlite_has_a_trigram_index() {
        // If a rusqlite upgrade ever drops FTS5 or trigram, fail here rather
        // than in every recall.
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE VIRTUAL TABLE t USING fts5 (x, tokenize = 'trigram')")
            .unwrap();
    }

    #[test]
    fn nothing_recorded_is_nothing_found() {
        let (_dir, recall) = scratch();
        assert_eq!(recall.search(&query(&[])).unwrap(), vec![]);
        assert!(!recall.path().exists(), "a search creates no file");
    }

    #[test]
    fn the_index_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        let mode = std::fs::metadata(recall.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_baseline_reading_makes_its_title_findable() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[
                (
                    pr(1),
                    sighting("Rewrite the web services client", State::Open),
                ),
                (pr(2), sighting("Tidy the changelog", State::Merged)),
            ],
            &[],
        );
        let hits = recall.search(&query(&["services"])).unwrap();
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        assert_eq!(
            hits[0].url.as_deref(),
            Some("https://github.com/dpep/inkling/pull/1")
        );
        assert_eq!(hits[0].state, "open");
        assert_eq!(
            excerpts(&hits[0]),
            vec![(Field::Title, "Rewrite the web [services] client")]
        );
    }

    #[test]
    fn a_link_finds_only_what_it_links() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[
                (pr(7), sighting("Seven", State::Open)),
                (pr(70), sighting("Seventy", State::Open)),
            ],
            &[],
        );
        let link = |words: &[&str]| Query {
            links: vec![pr(7).key()],
            ..query(words)
        };
        let hits = recall.search(&link(&[])).unwrap();
        assert_eq!(keys(&hits), [pr(7).key()]);
        assert_eq!(
            excerpts(&hits[0]),
            [(Field::Key, "[github.com/dpep/inkling#7]")]
        );
        let hits = recall.search(&link(&["seven"])).unwrap();
        assert_eq!(keys(&hits), [pr(7).key(), pr(70).key()]);
    }

    #[test]
    fn partial_words_and_repository_names_match() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[(
                pr(1),
                sighting("Rewrite the web services client", State::Open),
            )],
            &[],
        );
        assert_eq!(recall.search(&query(&["servi"])).unwrap().len(), 1);
        assert_eq!(recall.search(&query(&["inkling"])).unwrap().len(), 1);
        assert_eq!(recall.search(&query(&["SERVICES"])).unwrap().len(), 1);
        assert_eq!(recall.search(&query(&["graphql"])).unwrap().len(), 0);
    }

    #[test]
    fn a_word_too_short_for_the_index_still_matches() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[(pr(1), sighting("Speed up CI on arm", State::Open))],
            &[],
        );
        let hits = recall.search(&query(&["CI"])).unwrap();
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        assert_eq!(
            excerpts(&hits[0]),
            vec![(Field::Title, "Speed up [CI] on arm")]
        );
    }

    #[test]
    fn a_retitled_item_is_found_by_its_new_title_only() {
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("WIP", State::Draft))], &[]);
        recall.readings(
            Utc::now(),
            &[(pr(1), sighting("Recall index", State::Open))],
            &[],
        );
        assert_eq!(recall.search(&query(&["WIP"])).unwrap().len(), 0);
        let hits = recall.search(&query(&["recall"])).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].state, "open");
    }

    #[test]
    fn what_a_session_wrote_is_findable_and_marks_it_as_ours() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[
                (pr(1), sighting("Recall", State::Open)),
                (pr(2), sighting("Other", State::Open)),
            ],
            &[],
        );
        recall.notes(
            Utc::now(),
            "session-abc",
            &[
                Note::Did {
                    reference: pr(1),
                    action: "opened".into(),
                },
                Note::Said {
                    reference: pr(1),
                    action: "wrote".into(),
                    title: Some("A title the reading replaced".into()),
                    text: "Adds a REST endpoint for the API".into(),
                },
            ],
        );
        let hits = recall.search(&query(&["endpoint"])).unwrap();
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        assert_eq!(hits[0].did, vec!["opened", "wrote"]);
        assert_eq!(hits[0].sessions, vec!["session-abc"]);
        assert_eq!(
            excerpts(&hits[0]),
            vec![(Field::Wrote, "Adds a REST [endpoint] for the API")]
        );
        assert_eq!(hits[0].title, "Recall", "a reading's title wins");

        let mine = recall
            .search(&Query {
                mine: true,
                ..query(&[])
            })
            .unwrap();
        assert_eq!(keys(&mine), vec!["github.com/dpep/inkling#1"]);
        let theirs = recall
            .search(&Query {
                session: Some("other".into()),
                ..query(&[])
            })
            .unwrap();
        assert!(theirs.is_empty());
        let by_prefix = recall
            .search(&Query {
                session: Some("session-a".into()),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(by_prefix.len(), 1);
    }

    #[test]
    fn a_session_filter_shows_only_what_that_session_did() {
        let (_dir, recall) = scratch();
        let did = |session: &str, action: &str| {
            recall.notes(
                Utc::now(),
                session,
                &[Note::Did {
                    reference: pr(1),
                    action: action.into(),
                }],
            );
        };
        did("sessAAAA-1", "commented");
        did("sessBBBB-2", "merged");
        let hits = recall
            .search(&Query {
                session: Some("sessAAAA".into()),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(hits[0].did, vec!["commented"]);
        assert_eq!(hits[0].sessions, vec!["sessAAAA-1"]);
        let all = recall.search(&query(&[])).unwrap();
        assert_eq!(all[0].did, vec!["commented", "merged"]);
    }

    #[test]
    fn what_the_session_called_it_is_its_title_until_a_reading_lands() {
        let (_dir, recall) = scratch();
        recall.notes(
            Utc::now(),
            "s",
            &[Note::Said {
                reference: pr(9),
                action: "wrote".into(),
                title: Some("Recall: a local index".into()),
                text: "Recall: a local index\n\nBody".into(),
            }],
        );
        let hits = recall.search(&query(&["index"])).unwrap();
        assert_eq!(hits[0].title, "Recall: a local index");
        recall.readings(
            Utc::now(),
            &[(pr(9), sighting("Recall: renamed", State::Open))],
            &[],
        );
        let hits = recall.search(&query(&[])).unwrap();
        assert_eq!(hits[0].title, "Recall: renamed");
        assert_eq!(hits[0].state, "open");
    }

    #[test]
    fn being_read_again_is_not_activity() {
        let (_dir, recall) = scratch();
        recall.readings(ago(2), &[(pr(1), sighting("Quiet", State::Open))], &[]);
        recall.readings(ago(1), &[(pr(2), sighting("Newer", State::Open))], &[]);
        let window = Utc::now() - chrono::TimeDelta::minutes(30);
        // Polled again later, nothing moved.
        recall.readings(Utc::now(), &[(pr(1), sighting("Quiet", State::Open))], &[]);
        let hits = recall.search(&query(&[])).unwrap();
        assert_eq!(
            keys(&hits),
            vec!["github.com/dpep/inkling#2", "github.com/dpep/inkling#1"]
        );
        let since = recall
            .search(&Query {
                since: Some(window),
                ..query(&[])
            })
            .unwrap();
        assert!(since.is_empty(), "{since:?}");
    }

    #[test]
    fn read_late_is_dated_by_what_happened() {
        let (_dir, recall) = scratch();
        let mut old = sighting("Merged long ago", State::Merged);
        old.discussion = Some(Discussion {
            remarks: vec![Remark {
                id: "IC_1".into(),
                at: "2024-04-29T10:00:00Z".parse().unwrap(),
                by: "@sarah".into(),
                lines: 0,
                body: true,
                approval: false,
            }],
            total: 1,
            complete_after: None,
        });
        let window = Utc::now() - chrono::TimeDelta::hours(1);
        recall.readings(Utc::now(), &[(pr(1), old)], &[]);
        let hits = recall.search(&query(&[])).unwrap();
        assert_eq!(hits[0].last_activity, "2024-04-29T10:00:00Z");
        let since = recall
            .search(&Query {
                since: Some(window),
                ..query(&[])
            })
            .unwrap();
        assert!(since.is_empty(), "{since:?}");
    }

    #[test]
    fn ours_in_a_window_means_done_in_that_window() {
        let (_dir, recall) = scratch();
        recall.notes(
            ago(1),
            "s",
            &[Note::Did {
                reference: pr(1),
                action: "opened".into(),
            }],
        );
        let window = Utc::now() - chrono::TimeDelta::minutes(30);
        // Something else happened to it since — not by us.
        recall.readings(Utc::now(), &[], &[event(pr(1), "by @alice")]);
        recall.notes(
            Utc::now(),
            "s",
            &[Note::Did {
                reference: pr(2),
                action: "pushed".into(),
            }],
        );
        let mine = recall
            .search(&Query {
                mine: true,
                since: Some(window),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(keys(&mine), vec!["github.com/dpep/inkling#2"]);
        let anyone = recall
            .search(&Query {
                since: Some(window),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(anyone.len(), 2);
    }

    #[test]
    fn a_summary_counts_what_the_index_holds() {
        let (_dir, recall) = scratch();
        assert_eq!(recall.summary().unwrap(), None);
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        recall.notes(
            Utc::now(),
            "s",
            &[Note::Said {
                reference: pr(1),
                action: "wrote".into(),
                title: None,
                text: "hi".into(),
            }],
        );
        let before = std::fs::read(recall.path()).unwrap();
        let summary = recall.summary().unwrap().unwrap();
        assert_eq!(
            std::fs::read(recall.path()).unwrap(),
            before,
            "probing writes nothing"
        );
        assert_eq!((summary.items, summary.written), (1, 1));
        assert!(summary.bytes > 0);
        assert!(summary.since.is_some());
        assert_eq!(summary.unwritable, None);
    }

    #[test]
    fn a_summary_says_when_it_was_last_written() {
        let (_dir, recall) = scratch();
        let mut read = sighting("One", State::Open);
        read.discussion = Some(Discussion {
            remarks: vec![Remark {
                id: "IC_1".into(),
                at: "2024-04-29T10:00:00Z".parse().unwrap(),
                by: "@sarah".into(),
                lines: 0,
                body: true,
                approval: false,
            }],
            total: 1,
            complete_after: None,
        });
        let at: DateTime<Utc> = "2026-12-01T09:00:00Z".parse().unwrap();
        recall.readings(at, &[(pr(1), read)], &[]);
        let summary = recall.summary().unwrap().unwrap();
        assert_eq!(
            summary.last_written.as_deref(),
            Some("2026-12-01T09:00:00Z")
        );
        recall.notes(
            at + chrono::TimeDelta::hours(1),
            "s",
            &[Note::Did {
                reference: pr(1),
                action: "viewed".into(),
            }],
        );
        let summary = recall.summary().unwrap().unwrap();
        assert_eq!(
            summary.last_written.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
    }

    #[test]
    fn a_summary_says_when_the_index_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt;
        let unwritable = |break_it: &dyn Fn(&Path)| {
            let (_dir, recall) = scratch();
            recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
            break_it(recall.path());
            recall.summary().unwrap().unwrap().unwritable
        };
        let read_only = unwritable(&|path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400)).unwrap()
        });
        assert!(
            read_only.as_ref().is_some_and(|e| e.contains("read-only")),
            "{read_only:?}"
        );
        let dropped = unwritable(&|path| {
            Connection::open(path)
                .unwrap()
                .execute_batch("DROP TABLE search")
                .unwrap()
        });
        assert!(dropped.is_some_and(|e| e.contains("search")));
    }

    fn event(reference: Reference, detail: &str) -> Event {
        Event {
            detail: Some(detail.into()),
            ..Event::new(
                1,
                Utc::now(),
                reference,
                Transition::new(Axis::State, "open", "merged"),
            )
        }
    }

    #[test]
    fn writers_in_several_processes_take_turns_rather_than_lose_rows() {
        // Each thread its own connection, as the hook and the server are.
        let (_dir, recall) = scratch();
        let writers: Vec<_> = (0..4)
            .map(|n| {
                let recall = recall.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        recall.notes(
                            Utc::now(),
                            &format!("s{n}"),
                            &[Note::Said {
                                reference: pr(i),
                                action: "wrote".into(),
                                title: None,
                                text: format!("words {n} {i}"),
                            }],
                        );
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let rows: i64 = Connection::open(recall.path())
            .unwrap()
            .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 200);
    }

    #[test]
    fn a_letter_that_lowercases_shorter_does_not_break_an_excerpt() {
        // U+212A KELVIN SIGN: three bytes, lowercases to a one-byte `k`.
        assert_eq!(
            around("the kat \u{fc}nd", "\u{212A}at"),
            "the [kat] \u{fc}nd"
        );
        assert_eq!(
            around("\u{212A}elvin scale", "elvin"),
            "\u{212A}elvin scale"
        );
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[(pr(1), sighting("the kat \u{fc}nd", State::Open))],
            &[],
        );
        recall.search(&query(&["\u{212A}at"])).unwrap();
    }

    #[test]
    fn like_wildcards_in_the_words_are_literal() {
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("Plain", State::Open))], &[]);
        recall.readings(
            Utc::now(),
            &[(pr(2), sighting("100% done", State::Open))],
            &[],
        );
        assert_eq!(recall.search(&query(&["_"])).unwrap().len(), 0);
        assert_eq!(
            keys(&recall.search(&query(&["%"])).unwrap()),
            vec!["github.com/dpep/inkling#2"]
        );
        assert_eq!(recall.search(&query(&["", " "])).unwrap().len(), 0);
        let who = Query {
            who: Some("%".into()),
            ..query(&[])
        };
        assert!(recall.search(&who).unwrap().is_empty());
    }

    #[test]
    fn a_quiet_poll_writes_nothing() {
        let (_dir, recall) = scratch();
        let read = [(pr(1), sighting("Same", State::Open))];
        recall.readings(Utc::now(), &read, &[]);
        let before = std::fs::read(recall.path()).unwrap();
        let wal =
            |p: &Path| std::fs::metadata(format!("{}-wal", p.display())).map_or(0, |m| m.len());
        let wal_before = wal(recall.path());
        recall.readings(Utc::now() + chrono::TimeDelta::hours(1), &read, &[]);
        assert_eq!(wal(recall.path()), wal_before, "nothing new in the log");
        assert_eq!(std::fs::read(recall.path()).unwrap(), before);
    }

    /// A pull request merged by `who`, and the transition that says so.
    fn merged(reference: Reference, who: &str, at: DateTime<Utc>) -> (Sighting, Event) {
        let mut read = sighting("Merged", State::Merged);
        read.by.merged = Some(who.into());
        let event = Event {
            at,
            ..event(reference, &format!("by {who}"))
        };
        (read, event)
    }

    #[test]
    fn who_in_a_window_means_involved_in_that_window() {
        let (_dir, recall) = scratch();
        let (read, moved) = merged(pr(1), "@alice", ago(1));
        recall.readings(ago(1), &[(pr(1), read)], &[moved]);
        let window = Utc::now() - chrono::TimeDelta::minutes(30);
        let mut drafted = sighting("Draft", State::Draft);
        drafted.by.draft = Some("@bob".into());
        let mut toggled = event(pr(1), "by @bob");
        (toggled.from, toggled.to) = ("merged".into(), "draft".into());
        recall.readings(Utc::now(), &[(pr(1), drafted)], &[toggled]);
        let alice = Query {
            who: Some("alice".into()),
            since: Some(window),
            ..query(&[])
        };
        assert!(recall.search(&alice).unwrap().is_empty());
        let bob = Query {
            who: Some("bob".into()),
            since: Some(window),
            ..query(&[])
        };
        assert_eq!(recall.search(&bob).unwrap().len(), 1);
    }

    #[test]
    fn who_matches_people_never_a_check_name() {
        let (_dir, recall) = scratch();
        let (read, moved) = merged(pr(1), "@alice", Utc::now());
        recall.readings(Utc::now(), &[(pr(1), read)], &[moved]);
        let mut red = event(pr(2), "build");
        (red.axis, red.from, red.to) = (Axis::Checks, "pending".into(), "failure".into());
        recall.readings(Utc::now(), &[(pr(2), sighting("Red", State::Open))], &[red]);
        let who = |name: &str| {
            recall
                .search(&Query {
                    who: Some(name.into()),
                    ..query(&[])
                })
                .unwrap()
        };
        assert!(who("build").is_empty(), "a check is not a person");
        let hits = who("alice");
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        assert_eq!(hits[0].people, vec!["@alice"], "and says who merged it");
    }

    #[test]
    fn who_merged_long_ago_does_not_make_it_recent() {
        let (_dir, recall) = scratch();
        let mut read = sighting("Merged long ago", State::Merged);
        read.by.merged = Some("@alice".into());
        read.discussion = Some(Discussion {
            remarks: vec![Remark {
                id: "IC_1".into(),
                at: "2024-04-29T10:00:00Z".parse().unwrap(),
                by: "@sarah".into(),
                lines: 0,
                body: true,
                approval: false,
            }],
            total: 1,
            complete_after: None,
        });
        // A first reading: no transition says when it merged.
        recall.readings(Utc::now(), &[(pr(1), read)], &[]);
        let hits = recall
            .search(&Query {
                who: Some("alice".into()),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(hits[0].last_activity, "2024-04-29T10:00:00Z");
    }

    #[test]
    fn a_merge_and_a_draft_toggle_are_dated_when_the_provider_says() {
        let (_dir, recall) = scratch();
        let merged_at: DateTime<Utc> = "2026-11-30T03:43:00Z".parse().unwrap();
        let mut read = sighting("Merged", State::Merged);
        read.by.merged = Some("@alice".into());
        read.by.merged_at = Some(merged_at);
        // A first reading, long after the merge.
        recall.readings(Utc::now(), &[(pr(1), read)], &[]);
        let drafted_at: DateTime<Utc> = "2026-11-29T01:00:00Z".parse().unwrap();
        let mut drafted = sighting("Draft", State::Draft);
        drafted.by.draft = Some("@bob".into());
        drafted.by.draft_at = Some(drafted_at);
        recall.readings(Utc::now(), &[(pr(2), drafted)], &[]);
        let last = |who: &str| {
            recall
                .search(&Query {
                    who: Some(who.into()),
                    ..query(&[])
                })
                .unwrap()[0]
                .last_activity
                .clone()
        };
        assert_eq!(last("alice"), stamp(merged_at));
        assert_eq!(last("bob"), stamp(drafted_at));
    }

    #[test]
    fn who_matches_whoever_posted_in_a_watched_channel() {
        let (_dir, recall) = scratch();
        let channel = Reference::SlackChannel {
            channel: "C0123ABC".into(),
            name: Some("eng".into()),
        };
        let mut read = sighting("#eng", State::Open);
        read.standing = Standing::Channel {
            count: 1,
            newest: Some("1764583200.000100".into()),
            arrived: [("1764583200.000100".to_string(), "U1".to_string())].into(),
            more: false,
        };
        read.by.names = [("U1".to_string(), "sarah".to_string())].into();
        recall.readings(Utc::now(), &[(channel, read)], &[]);
        let hits = recall
            .search(&Query {
                who: Some("sarah".into()),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(keys(&hits), vec!["slack:C0123ABC"]);
        assert_eq!(hits[0].people, vec!["@sarah"]);
        assert_eq!(hits[0].last_activity, "2025-12-01T10:00:00Z");
    }

    #[test]
    fn the_same_thing_done_again_after_an_hour_is_logged_again() {
        let (_dir, recall) = scratch();
        let viewed = [Note::Did {
            reference: pr(1),
            action: "viewed".into(),
        }];
        let start = ago(3);
        for minutes in [0, 59, 61] {
            recall.notes(start + chrono::TimeDelta::minutes(minutes), "s", &viewed);
        }
        let rows: i64 = Connection::open(recall.path())
            .unwrap()
            .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2, "the window runs from the last row logged");
    }

    #[test]
    fn a_huge_body_is_kept_to_its_first_64_kib() {
        let (_dir, recall) = scratch();
        // Odd-length lead, so the cap falls inside a two-byte character.
        let text = format!("a{}", "\u{e9}".repeat(40_000));
        recall.notes(
            Utc::now(),
            "s",
            &[Note::Said {
                reference: pr(1),
                action: "wrote".into(),
                title: None,
                text,
            }],
        );
        let connection = Connection::open(recall.path()).unwrap();
        let stored =
            |sql: &str| -> i64 { connection.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(stored("SELECT length(CAST(text AS BLOB)) FROM log"), 65_535);
        assert_eq!(
            stored("SELECT length(CAST(body AS BLOB)) FROM search WHERE log IS NOT NULL"),
            65_535
        );
    }

    #[test]
    fn a_session_prefix_naming_two_sessions_is_refused_with_both() {
        let (_dir, recall) = scratch();
        for (session, n) in [("abc11111-aaaa", 1), ("abc22222-bbbb", 2)] {
            recall.notes(
                Utc::now(),
                session,
                &[Note::Did {
                    reference: pr(n),
                    action: "opened".into(),
                }],
            );
        }
        let session = |prefix: &str| {
            recall.search(&Query {
                session: Some(prefix.into()),
                ..query(&[])
            })
        };
        let error = session("abc").unwrap_err();
        assert!(
            error.contains("abc11111") && error.contains("abc22222"),
            "{error}"
        );
        assert_eq!(
            keys(&session("abc2").unwrap()),
            vec!["github.com/dpep/inkling#2"]
        );
    }

    #[test]
    fn the_same_thing_done_again_soon_is_logged_once() {
        let (_dir, recall) = scratch();
        let viewed = Note::Did {
            reference: pr(1),
            action: "viewed".into(),
        };
        recall.notes(Utc::now(), "s1", &[viewed.clone(), viewed.clone()]);
        recall.notes(Utc::now(), "s2", &[viewed]);
        let rows: i64 = Connection::open(recall.path())
            .unwrap()
            .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2, "once per session");
    }

    #[test]
    fn who_matches_commenters() {
        let (_dir, recall) = scratch();
        let mut talked = sighting("Web services", State::Open);
        talked.discussion = Some(Discussion {
            remarks: vec![Remark {
                id: "IC_1".into(),
                at: "2026-12-01T10:00:00Z".parse().unwrap(),
                by: "@sarah".into(),
                lines: 0,
                body: true,
                approval: false,
            }],
            total: 1,
            complete_after: None,
        });
        recall.readings(
            Utc::now(),
            &[
                (pr(1), talked.clone()),
                (pr(2), sighting("Quiet", State::Open)),
            ],
            &[],
        );
        // Read again: the same comment is logged once.
        recall.readings(Utc::now(), &[(pr(1), talked)], &[]);
        let hits = recall
            .search(&Query {
                who: Some("Sarah".into()),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        assert_eq!(hits[0].people, vec!["@sarah"]);
    }

    #[test]
    fn a_time_window_keeps_what_happened_in_it() {
        let (_dir, recall) = scratch();
        let mut old = sighting("Old", State::Open);
        old.discussion = None;
        recall.readings(Utc::now(), &[(pr(1), old)], &[]);
        let later = Utc::now() + chrono::TimeDelta::days(1);
        let hits = recall
            .search(&Query {
                since: Some(later),
                ..query(&[])
            })
            .unwrap();
        assert!(hits.is_empty());
        let earlier = Utc::now() - chrono::TimeDelta::days(1);
        let hits = recall
            .search(&Query {
                since: Some(earlier),
                ..query(&[])
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        let hits = recall
            .search(&Query {
                until: Some(earlier),
                ..query(&[])
            })
            .unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn without_words_the_newest_comes_first_and_the_limit_holds() {
        let (_dir, recall) = scratch();
        recall.readings(ago(1), &[(pr(1), sighting("First", State::Open))], &[]);
        recall.readings(Utc::now(), &[(pr(2), sighting("Second", State::Open))], &[]);
        let hits = recall.search(&query(&[])).unwrap();
        assert_eq!(
            keys(&hits),
            vec!["github.com/dpep/inkling#2", "github.com/dpep/inkling#1"]
        );
        let hits = recall
            .search(&Query {
                limit: 1,
                ..query(&[])
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn an_older_file_climbs_the_ladder_and_keeps_its_rows() {
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        let ladder = [MIGRATIONS, &["ALTER TABLE log ADD COLUMN extra TEXT"]].concat();
        let mut connection = Connection::open(recall.path()).unwrap();
        migrate(&mut connection, &ladder).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, ladder.len() as i64);
        connection
            .execute(
                "INSERT INTO log (key, at, kind, extra) VALUES ('k', 't', 'did', 'x')",
                [],
            )
            .unwrap();
        let items: i64 = connection
            .query_row("SELECT count(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(items, 1);
        // Run again, and by a build that stops short: nothing to do, and no
        // step runs twice.
        migrate(&mut connection, &ladder).unwrap();
        let error = migrate(&mut connection, MIGRATIONS).unwrap_err();
        assert!(error.contains("newer version"), "{error}");
    }

    #[test]
    fn reading_a_read_only_index_leaves_nothing_behind_to_fix() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        let mode = |m| std::fs::set_permissions(recall.path(), std::fs::Permissions::from_mode(m));
        mode(0o400).unwrap();
        assert_eq!(recall.search(&query(&["one"])).unwrap().len(), 1);
        let summary = recall.summary().unwrap().unwrap();
        assert!(summary.unwritable.is_some());
        for suffix in ["-wal", "-shm"] {
            let sidecar = format!("{}{suffix}", recall.path().display());
            assert!(!Path::new(&sidecar).exists(), "a read created {sidecar}");
        }
        // Fixing the file's permissions is the whole fix.
        mode(0o600).unwrap();
        assert_eq!(recall.summary().unwrap().unwrap().unwritable, None);
        recall.readings(Utc::now(), &[(pr(2), sighting("Two", State::Open))], &[]);
        assert_eq!(recall.search(&query(&[])).unwrap().len(), 2);
    }

    #[test]
    fn writing_a_read_only_index_leaves_nothing_behind_to_fix() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        let mode = |m| std::fs::set_permissions(recall.path(), std::fs::Permissions::from_mode(m));
        mode(0o400).unwrap();
        recall.readings(Utc::now(), &[(pr(2), sighting("Two", State::Open))], &[]);
        for suffix in ["-wal", "-shm"] {
            let sidecar = format!("{}{suffix}", recall.path().display());
            assert!(!Path::new(&sidecar).exists(), "a write created {sidecar}");
        }
        mode(0o600).unwrap();
        recall.readings(Utc::now(), &[(pr(3), sighting("Three", State::Open))], &[]);
        assert_eq!(recall.search(&query(&[])).unwrap().len(), 2);
    }

    #[test]
    fn a_read_only_sidecar_is_named_with_the_way_out() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        let path = recall.path().display().to_string();
        let shm = format!("{path}-shm");
        std::fs::write(&shm, b"").unwrap();
        std::fs::set_permissions(&shm, std::fs::Permissions::from_mode(0o400)).unwrap();
        let error = recall.summary().unwrap().unwrap().unwritable.unwrap();
        assert!(error.starts_with("recall.db-shm is read-only"), "{error}");
        assert!(error.contains(&format!("delete {path}*")), "{error}");
    }

    #[test]
    fn a_first_version_file_is_renamed_and_keeps_its_rows() {
        let (_dir, recall) = scratch();
        let mut v1 = Connection::open(recall.path()).unwrap();
        migrate(&mut v1, &MIGRATIONS[..1]).unwrap();
        v1.execute_batch(
            "INSERT INTO items (key, kind, title, first_seen, last_seen)
                 VALUES ('github.com/dpep/inkling#1', 'github', 'Old row', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
             INSERT INTO log (key, at, kind, actor, what, source)
                 VALUES ('github.com/dpep/inkling#1', '2026-12-01T00:00:00Z', 'remark', '@sarah', 'commented', 'github.com/dpep/inkling#1#IC_1');
             INSERT INTO search (key, log, body) VALUES ('github.com/dpep/inkling#1', NULL, 'Old row');",
        )
        .unwrap();
        drop(v1);
        // A read migrates a file it can write, rather than failing on a column.
        assert_eq!(recall.search(&query(&["old"])).unwrap().len(), 1);
        // The old remark is still deduplicated by where it came from.
        let mut read = sighting("Old row", State::Open);
        read.discussion = Some(Discussion {
            remarks: vec![Remark {
                id: "IC_1".into(),
                at: "2026-12-01T00:00:00Z".parse().unwrap(),
                by: "@sarah".into(),
                lines: 0,
                body: true,
                approval: false,
            }],
            total: 1,
            complete_after: None,
        });
        recall.readings(Utc::now(), &[(pr(1), read)], &[]);
        let hits = recall
            .search(&Query {
                source: Some("github".into()),
                who: Some("sarah".into()),
                ..query(&["old"])
            })
            .unwrap();
        assert_eq!(keys(&hits), vec!["github.com/dpep/inkling#1"]);
        let rows: i64 = Connection::open(recall.path())
            .unwrap()
            .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn a_read_only_first_version_file_says_how_to_upgrade_it() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, recall) = scratch();
        let mut v1 = Connection::open(recall.path()).unwrap();
        migrate(&mut v1, &MIGRATIONS[..1]).unwrap();
        drop(v1);
        std::fs::set_permissions(recall.path(), std::fs::Permissions::from_mode(0o400)).unwrap();
        let error = recall.search(&query(&[])).unwrap_err();
        let path = recall.path().display().to_string();
        assert!(error.contains("older version"), "{error}");
        assert!(error.contains("make it writable"), "{error}");
        assert!(error.contains(&format!("delete {path}*")), "{error}");
    }

    #[test]
    fn reading_some_other_database_leaves_it_as_it_was() {
        let (_dir, recall) = scratch();
        Connection::open(recall.path())
            .unwrap()
            .execute_batch("CREATE TABLE other (x); INSERT INTO other VALUES (1);")
            .unwrap();
        let before = std::fs::read(recall.path()).unwrap();
        assert_eq!(recall.search(&query(&["x"])).unwrap(), vec![]);
        assert_eq!(recall.summary().unwrap(), None);
        assert_eq!(std::fs::read(recall.path()).unwrap(), before);
        assert!(!Path::new(&format!("{}-wal", recall.path().display())).exists());
    }

    #[test]
    fn an_index_in_a_directory_it_cannot_write_still_reads() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("Frozen", State::Open))], &[]);
        let mode = |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        let found = recall.search(&query(&["frozen"]));
        mode(0o700).unwrap();
        assert_eq!(found.unwrap().len(), 1);
    }

    #[test]
    fn something_other_than_a_file_at_the_path_is_refused_not_waited_on() {
        let (_dir, recall) = scratch();
        let made = std::process::Command::new("mkfifo")
            .arg(recall.path())
            .status()
            .unwrap();
        assert!(made.success());
        // Opening a FIFO blocks until a writer comes, which none will.
        let (tx, rx) = std::sync::mpsc::channel();
        let path = recall.path().to_path_buf();
        std::thread::spawn(move || {
            let recall = Recall::new(path);
            recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
            let _ = tx.send((recall.search(&query(&[])), recall.summary()));
        });
        let (found, summary) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("hung on a FIFO");
        for error in [found.unwrap_err(), summary.unwrap_err()] {
            assert!(error.contains("isn't a regular file"), "{error}");
        }
    }

    #[test]
    fn an_index_that_could_never_be_created_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, recall) = scratch();
        let frozen = dir.path().join("frozen");
        std::fs::create_dir(&frozen).unwrap();
        let link = Recall::new(dir.path().join("link.db"));
        std::os::unix::fs::symlink(frozen.join("recall.db"), link.path()).unwrap();
        let inside = Recall::new(frozen.join("recall.db"));
        let deeper = Recall::new(frozen.join("sub/recall.db"));
        assert_eq!(recall.uncreatable(), None);
        assert_eq!(link.uncreatable(), None);
        let mode = |m| std::fs::set_permissions(&frozen, std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        let blocked = [&inside, &link, &deeper].map(Recall::uncreatable);
        mode(0o700).unwrap();
        for why in blocked {
            let why = why.expect("can't be created");
            assert!(
                why.contains(&format!("{} isn't writable", frozen.display())),
                "{why}"
            );
        }
        assert_eq!(recall.uncreatable(), None, "a writable directory");
    }

    #[test]
    fn a_damaged_index_says_what_it_is_and_how_to_start_over() {
        let (_dir, recall) = scratch();
        std::fs::write(
            recall.path(),
            b"not sqlite at all, but long enough to have a header",
        )
        .unwrap();
        for error in [
            recall.search(&query(&[])).unwrap_err(),
            recall.summary().unwrap_err(),
        ] {
            let path = recall.path().display().to_string();
            assert!(error.starts_with("can't read the recall index"), "{error}");
            assert!(error.contains("not a database"), "{error}");
            assert!(error.contains(&format!("delete {path}*")), "{error}");
        }
    }

    #[test]
    fn one_row_that_isnt_text_doesnt_fail_every_search() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[
                (pr(1), sighting("Fine", State::Open)),
                (pr(2), sighting("Fine too", State::Open)),
            ],
            &[],
        );
        let connection = Connection::open(recall.path()).unwrap();
        connection
            .execute_batch(
                "UPDATE items SET title = CAST(x'46696e65ff' AS TEXT) WHERE key LIKE '%#1';
                 UPDATE search SET body = CAST(x'46696e65ff' AS TEXT) WHERE key LIKE '%#1';",
            )
            .unwrap();
        let hits = recall.search(&query(&["fine"])).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter().any(|hit| hit.title == "Fine\u{fffd}"),
            "{hits:?}"
        );
    }

    #[test]
    fn a_newer_schema_is_left_alone() {
        let (_dir, recall) = scratch();
        recall.readings(Utc::now(), &[(pr(1), sighting("One", State::Open))], &[]);
        Connection::open(recall.path())
            .unwrap()
            .execute_batch("PRAGMA user_version = 99")
            .unwrap();
        // Writes drop quietly; reads refuse with a reason.
        recall.readings(Utc::now(), &[(pr(2), sighting("Two", State::Open))], &[]);
        let error = recall.search(&query(&[])).unwrap_err();
        assert!(error.contains("newer version"), "{error}");
    }

    #[test]
    fn a_quote_in_the_words_is_not_query_syntax() {
        let (_dir, recall) = scratch();
        recall.readings(
            Utc::now(),
            &[(pr(1), sighting("Say \"hello\" OR NOT", State::Open))],
            &[],
        );
        assert_eq!(recall.search(&query(&["\"hello\""])).unwrap().len(), 1);
        assert_eq!(recall.search(&query(&["NOT"])).unwrap().len(), 1);
    }
}
