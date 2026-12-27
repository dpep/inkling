//! Texts and contacts, read from the SQLite databases the Messages and
//! Contacts apps keep on this Mac. Read-only, always: these are the user's
//! own records, and inkling only watches.
//!
//! Opening either needs Full Disk Access for whatever started inkling — the
//! terminal, usually — which no error here can grant.

use crate::domain::texts::{Person, handle_key, merged};
use crate::ports::{RefError, TextProvider, TextStatus};
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The Messages database, `~/Library/Messages/chat.db`.
pub struct TextsDb {
    path: PathBuf,
}

impl TextsDb {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

fn open(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| match e.to_string() {
        denied if denied.contains("authorization denied") => format!(
            "{}: not allowed; grant Full Disk Access to the app inkling runs under",
            path.display()
        ),
        other => format!("{}: {other}", path.display()),
    })
}

impl TextProvider for TextsDb {
    fn read(&self, handles: &[String], after: Option<i64>) -> Result<TextStatus, RefError> {
        let read = || -> Result<TextStatus, String> {
            let db = open(&self.path)?;
            let failed = |e: rusqlite::Error| format!("{}: {e}", self.path.display());
            let newest: Option<i64> = db
                .query_row("SELECT max(ROWID) FROM message", [], |row| row.get(0))
                .map_err(failed)?;
            let (Some(after), Some(newest)) = (after, newest) else {
                return Ok(TextStatus {
                    newest,
                    arrived: BTreeSet::new(),
                });
            };
            // One person is often several handles — a number for SMS and for
            // iMessage, an address — each its own row.
            let mut rows = db.prepare("SELECT ROWID, id FROM handle").map_err(failed)?;
            let theirs: Vec<i64> = rows
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(failed)?
                .filter_map(Result::ok)
                .filter(|(_, id)| handle_key(id).is_some_and(|key| handles.contains(&key)))
                .map(|(rowid, _)| rowid)
                .collect();
            if theirs.is_empty() {
                return Ok(TextStatus {
                    newest: Some(newest),
                    arrived: BTreeSet::new(),
                });
            }
            let listed: Vec<String> = theirs.iter().map(i64::to_string).collect();
            // Not tapbacks (associated messages) or group events (item types):
            // only what they wrote.
            let sql = format!(
                "SELECT ROWID FROM message \
                 WHERE ROWID > ?1 AND ROWID <= ?2 AND is_from_me = 0 \
                 AND coalesce(associated_message_type, 0) = 0 AND coalesce(item_type, 0) = 0 \
                 AND handle_id IN ({})",
                listed.join(",")
            );
            let mut found = db.prepare(&sql).map_err(failed)?;
            let arrived = found
                .query_map([after, newest], |row| row.get::<_, i64>(0))
                .map_err(failed)?
                .collect::<Result<BTreeSet<i64>, _>>()
                .map_err(failed)?;
            Ok(TextStatus {
                newest: Some(newest),
                arrived,
            })
        };
        read().map_err(RefError::Other)
    }
}

/// Everyone in Contacts with a name, across every account synced to this
/// Mac: `dir` is `~/Library/Application Support/AddressBook`, whose own
/// database and each of `Sources/*` hold some of them.
pub fn people(dir: &Path) -> Result<Vec<Person>, String> {
    let mut databases = vec![dir.join("AddressBook-v22.abcddb")];
    if let Ok(sources) = std::fs::read_dir(dir.join("Sources")) {
        databases.extend(
            sources
                .filter_map(Result::ok)
                .map(|source| source.path().join("AddressBook-v22.abcddb")),
        );
    }
    let mut found = Vec::new();
    let mut opened = false;
    for database in databases.iter().filter(|path| path.exists()) {
        found.extend(people_in(database)?);
        opened = true;
    }
    match opened {
        true => Ok(merged(found)),
        false => Err(format!("{}: no Contacts database there", dir.display())),
    }
}

fn people_in(path: &Path) -> Result<Vec<Person>, String> {
    let db = open(path)?;
    let failed = |e: rusqlite::Error| format!("{}: {e}", path.display());
    let mut rows = db
        .prepare(
            "SELECT trim(coalesce(r.ZFIRSTNAME, '') || ' ' || coalesce(r.ZLASTNAME, '')), \
                    r.ZORGANIZATION, h.handle \
             FROM ZABCDRECORD r JOIN ( \
               SELECT ZOWNER AS owner, ZFULLNUMBER AS handle FROM ZABCDPHONENUMBER \
               UNION ALL SELECT ZOWNER, ZADDRESS FROM ZABCDEMAILADDRESS \
             ) h ON h.owner = r.Z_PK",
        )
        .map_err(failed)?;
    let found = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(failed)?
        .filter_map(Result::ok)
        .filter_map(|(name, organization, handle)| {
            let name = match name.is_empty() {
                true => organization?,
                false => name,
            };
            Some(Person {
                name,
                handles: handle.as_deref().and_then(handle_key).into_iter().collect(),
            })
        })
        .collect();
    Ok(found)
}

/// Databases shaped like the real ones, holding only what is read, for tests
/// here and end to end.
pub mod fixture {
    use rusqlite::Connection;
    use std::path::Path;

    /// A Messages database with `handles` (row id, as Messages spells it).
    pub fn messages(path: &Path, handles: &[(i64, &str)]) {
        let db = Connection::open(path).expect("a messages fixture");
        db.execute_batch(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT,
               handle_id INTEGER DEFAULT 0, is_from_me INTEGER DEFAULT 0,
               associated_message_type INTEGER DEFAULT 0, item_type INTEGER DEFAULT 0);",
        )
        .expect("the messages schema");
        for (rowid, id) in handles {
            db.execute(
                "INSERT INTO handle (ROWID, id) VALUES (?1, ?2)",
                (rowid, id),
            )
            .expect("a handle");
        }
    }

    /// What every fixture message says, so a test can show it is never told.
    pub const WORDS: &str = "the gate code is 4417";

    /// One message from `handle` (a row id), or from me when `None`.
    pub fn text(path: &Path, handle: Option<i64>) {
        let db = Connection::open(path).expect("a messages fixture");
        db.execute(
            &format!(
                "INSERT INTO message (text, handle_id, is_from_me) VALUES ('{WORDS}', ?1, ?2)"
            ),
            (handle.unwrap_or(0), handle.is_none()),
        )
        .expect("a message");
    }

    /// A Contacts database under `dir`, with each person's phones and
    /// addresses.
    pub fn contacts(dir: &Path, people: &[(&str, &str, &[&str])]) {
        std::fs::create_dir_all(dir).expect("a contacts directory");
        let db = Connection::open(dir.join("AddressBook-v22.abcddb")).expect("a contacts fixture");
        db.execute_batch(
            "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY, ZFIRSTNAME VARCHAR,
               ZLASTNAME VARCHAR, ZORGANIZATION VARCHAR);
             CREATE TABLE ZABCDPHONENUMBER (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER,
               ZFULLNUMBER VARCHAR);
             CREATE TABLE ZABCDEMAILADDRESS (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER,
               ZADDRESS VARCHAR);",
        )
        .expect("the contacts schema");
        for (pk, (first, last, handles)) in people.iter().enumerate() {
            db.execute(
                "INSERT INTO ZABCDRECORD (Z_PK, ZFIRSTNAME, ZLASTNAME) VALUES (?1, ?2, ?3)",
                (pk as i64, first, last),
            )
            .expect("a contact");
            for handle in *handles {
                let table = match handle.contains('@') {
                    true => "ZABCDEMAILADDRESS (ZOWNER, ZADDRESS)",
                    false => "ZABCDPHONENUMBER (ZOWNER, ZFULLNUMBER)",
                };
                db.execute(
                    &format!("INSERT INTO {table} VALUES (?1, ?2)"),
                    (pk as i64, handle),
                )
                .expect("a handle");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    const PAT: i64 = 1;
    const SAM: i64 = 2;
    const PAT_BY_EMAIL: i64 = 3;

    fn messages(dir: &TempDir) -> (PathBuf, TextsDb) {
        let path = dir.path().join("chat.db");
        fixture::messages(
            &path,
            &[
                (PAT, "+14155550100"),
                (SAM, "+14155550122"),
                (PAT_BY_EMAIL, "Pat@Example.com"),
            ],
        );
        (path.clone(), TextsDb::new(path))
    }

    fn pat() -> Vec<String> {
        vec!["4155550100".into(), "pat@example.com".into()]
    }

    #[test]
    fn a_baseline_is_where_the_newest_message_is() {
        let dir = TempDir::new("texts-baseline");
        let (path, db) = messages(&dir);
        fixture::text(&path, Some(PAT));
        fixture::text(&path, Some(SAM));
        let status = db.read(&pat(), None).unwrap();
        assert_eq!(status.newest, Some(2));
        assert!(status.arrived.is_empty());
    }

    #[test]
    fn only_their_texts_after_the_last_read_arrive() {
        let dir = TempDir::new("texts-after");
        let (path, db) = messages(&dir);
        fixture::text(&path, Some(PAT)); // 1: before
        fixture::text(&path, Some(PAT)); // 2: theirs
        fixture::text(&path, Some(SAM)); // 3: someone else
        fixture::text(&path, None); // 4: mine
        fixture::text(&path, Some(PAT_BY_EMAIL)); // 5: theirs, by address
        let status = db.read(&pat(), Some(1)).unwrap();
        assert_eq!(status.newest, Some(5));
        assert_eq!(status.arrived, BTreeSet::from([2, 5]));
    }

    #[test]
    fn a_tapback_is_not_a_text() {
        let dir = TempDir::new("texts-tapback");
        let (path, db) = messages(&dir);
        fixture::text(&path, Some(PAT));
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO message (handle_id, associated_message_type) VALUES (?1, 2000)",
                [PAT],
            )
            .unwrap();
        assert!(db.read(&pat(), Some(1)).unwrap().arrived.is_empty());
    }

    #[test]
    fn a_missing_database_is_an_error_not_an_end() {
        let dir = TempDir::new("texts-missing");
        let db = TextsDb::new(dir.path().join("nope.db"));
        assert!(matches!(db.read(&pat(), Some(1)), Err(RefError::Other(_))));
    }

    #[test]
    fn contacts_are_read_from_every_account() {
        let dir = TempDir::new("contacts");
        fixture::contacts(dir.path(), &[("Pat", "Doe", &["(415) 555-0100"])]);
        fixture::contacts(
            &dir.path().join("Sources/A"),
            &[
                ("Pat", "Doe", &["pat@example.com"]),
                ("Sam", "Poe", &["+1 415 555 0122"]),
            ],
        );
        let mut found = people(dir.path()).unwrap();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            found,
            [
                Person {
                    name: "Pat Doe".into(),
                    handles: pat(),
                },
                Person {
                    name: "Sam Poe".into(),
                    handles: vec!["4155550122".into()],
                },
            ]
        );
    }
}
