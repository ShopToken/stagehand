//! Shared core for maestro, used by both the CLI and the TUI: state storage
//! and loopback address management.

pub mod config;
pub mod loopback;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, TransactionBehavior};

/// Schema migrations, applied in order. The database's `user_version` is the
/// number of migrations already applied, so only ever append to this list;
/// never edit or reorder an entry that has shipped.
const MIGRATIONS: &[&str] = &[
    // 1: notes
    "CREATE TABLE IF NOT EXISTS notes (
        id         INTEGER PRIMARY KEY,
        text       TEXT NOT NULL,
        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );",
    // 2: config
    "CREATE TABLE config (
        name  TEXT PRIMARY KEY NOT NULL,
        value TEXT NOT NULL
    );",
];

/// How long a connection waits on another process's write lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: i64,
    pub text: String,
    pub created_at: String,
}

/// Handle to maestro's state database.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// The default database location: `~/.maestro/maestro.db`.
    pub fn default_path() -> Result<PathBuf> {
        let home = std::env::home_dir().context("could not determine the home directory")?;
        Ok(home.join(".maestro").join("maestro.db"))
    }

    /// Open the database at `path`, creating it (and its parent directory) if
    /// needed, and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating directory {}", dir.display()))?;
        }

        let mut conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        // The CLI and TUI may have the database open at the same time: wait
        // for locks instead of failing, and use WAL so readers don't block
        // the writer.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        migrate(&mut conn).with_context(|| format!("migrating database {}", path.display()))?;
        Ok(Self { conn })
    }

    /// Add a note and return its id.
    pub fn add_note(&self, text: &str) -> Result<i64> {
        self.conn
            .execute("INSERT INTO notes (text) VALUES (?1)", [text])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// All notes, oldest first.
    pub fn list_notes(&self) -> Result<Vec<Note>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, text, created_at FROM notes ORDER BY id")?;
        let notes = stmt
            .query_map([], |row| {
                Ok(Note {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    created_at: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(notes)
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    // Take the write lock up front so two processes starting at once can't
    // both apply the same migration; the second one waits, then sees the
    // updated version.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = MIGRATIONS.len() as i64;

    if current > latest {
        bail!(
            "database schema version {current} is newer than this build of maestro supports \
             ({latest}); upgrade maestro"
        );
    }

    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current.max(0) as usize) {
        tx.execute_batch(sql)
            .with_context(|| format!("applying migration {}", index + 1))?;
    }
    tx.pragma_update(None, "user_version", latest)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_parent_directory_and_round_trips_notes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested").join("maestro.db");

        let store = Store::open(&path)?;
        let id = store.add_note("hello")?;
        let notes = store.list_notes()?;

        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].id, id);
        assert_eq!(notes[0].text, "hello");
        Ok(())
    }

    #[test]
    fn reopening_keeps_data_and_schema_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("maestro.db");

        Store::open(&path)?.add_note("kept")?;
        let store = Store::open(&path)?;

        assert_eq!(store.list_notes()?.len(), 1);
        let version: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, MIGRATIONS.len() as i64);
        let mode: String = store
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode, "wal");
        Ok(())
    }

    #[test]
    fn upgrades_a_database_from_an_older_schema() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("maestro.db");

        // A database as the first release left it: migration 1 only.
        let conn = Connection::open(&path)?;
        conn.execute_batch(MIGRATIONS[0])?;
        conn.execute("INSERT INTO notes (text) VALUES ('old')", [])?;
        conn.pragma_update(None, "user_version", 1)?;
        drop(conn);

        let store = Store::open(&path)?;
        assert_eq!(store.list_notes()?.len(), 1);
        store.config_set("custom", "value")?;
        assert_eq!(store.config_get("custom")?.as_deref(), Some("value"));
        Ok(())
    }

    #[test]
    fn two_handles_can_share_one_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("maestro.db");

        let a = Store::open(&path)?;
        let b = Store::open(&path)?;
        a.add_note("from a")?;
        b.add_note("from b")?;

        assert_eq!(a.list_notes()?.len(), 2);
        Ok(())
    }

    #[test]
    fn refuses_a_database_from_a_newer_build() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("maestro.db");

        Store::open(&path)?.conn.pragma_update(
            None,
            "user_version",
            MIGRATIONS.len() as i64 + 1,
        )?;

        let err = Store::open(&path).err().expect("open should fail");
        assert!(format!("{err:#}").contains("newer than this build"));
        Ok(())
    }
}
