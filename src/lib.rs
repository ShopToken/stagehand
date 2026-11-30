//! Shared core for stagehand, used by both the CLI and the TUI: state storage,
//! loopback address management, and the reverse proxy and name server in
//! front of the services.

pub mod config;
pub mod daemon;
pub mod deployment;
pub mod dns;
pub mod loopback;
pub mod proxy;
pub mod runner;
pub mod service;
pub mod worktree;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, TransactionBehavior};

/// Schema migrations, applied in order. The database's `user_version` is the
/// number of migrations already applied, so only ever append to this list;
/// never edit or reorder an entry that has shipped.
const MIGRATIONS: &[&str] = &[
    // 1: notes, a starter example (dropped again in 3)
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
    // 3: remove notes
    "DROP TABLE notes;",
    // 4: services
    "CREATE TABLE services (
        name       TEXT PRIMARY KEY NOT NULL,
        repo       TEXT NOT NULL,
        deps_start TEXT,
        start      TEXT NOT NULL,
        stop       TEXT,
        deps_stop  TEXT
    );",
    // 5: deployments, and the branch each one records per service
    "CREATE TABLE deployments (
        name   TEXT PRIMARY KEY NOT NULL,
        ip     TEXT NOT NULL UNIQUE,
        status TEXT NOT NULL DEFAULT 'stopped' CHECK (status IN ('running', 'stopped'))
    );
    CREATE TABLE deployment_branches (
        deployment TEXT NOT NULL REFERENCES deployments (name) ON DELETE CASCADE,
        service    TEXT NOT NULL REFERENCES services (name) ON DELETE CASCADE,
        branch     TEXT NOT NULL,
        PRIMARY KEY (deployment, service)
    );",
    // 6: the built-in default deployment, on localhost
    "INSERT INTO deployments (name, ip) VALUES ('default', '127.0.0.1')
     ON CONFLICT (name) DO UPDATE SET ip = excluded.ip;",
    // 7: the port a reverse proxy publishes each service on
    "ALTER TABLE services
         ADD COLUMN publish_port INTEGER CHECK (publish_port BETWEEN 1 AND 65535);
     CREATE UNIQUE INDEX services_publish_port ON services (publish_port);",
    // 8: the default deployment moves off localhost to the first of
    // stagehand's addresses; a deployment already there moves to a free one
    "UPDATE deployments
        SET ip = (SELECT column1
                    FROM (VALUES ('127.42.0.2'), ('127.42.0.3'), ('127.42.0.4'),
                                 ('127.42.0.5'), ('127.42.0.6'), ('127.42.0.7'),
                                 ('127.42.0.8'), ('127.42.0.9'), ('127.42.0.10'))
                   WHERE column1 NOT IN (SELECT ip FROM deployments)
                   ORDER BY length(column1), column1
                   LIMIT 1)
      WHERE ip = '127.42.0.1' AND name != 'default';
     UPDATE deployments SET ip = '127.42.0.1' WHERE name = 'default';",
];

/// Names of config values must be non-empty and contain no whitespace. `what` names the kind of thing in the error.
pub(crate) fn validate_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{what} can't be empty");
    }
    if name.chars().any(char::is_whitespace) {
        bail!("{what} `{name}` can't contain whitespace");
    }
    Ok(())
}

/// Longest label DNS allows.
const MAX_LABEL_LEN: usize = 63;

/// Whether `name` can be one label of a hostname: lowercase letters, digits
/// and hyphens, not starting or ending with a hyphen.
pub(crate) fn is_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_LABEL_LEN
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Services and deployments are published as `<service>.<deployment>.<domain>`,
/// so their names have to be hostname labels. `what` names the kind of thing
/// in the error.
pub(crate) fn validate_label(what: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{what} can't be empty");
    }
    if !is_label(name) {
        bail!(
            "{what} `{name}` must be lowercase letters, digits and hyphens (at most \
             {MAX_LABEL_LEN}), and can't start or end with a hyphen"
        );
    }
    Ok(())
}

/// What a `*_set` operation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    Created,
    Updated,
}

/// How long a connection waits on another process's write lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Handle to stagehand's state database.
pub struct Store {
    conn: Connection,
    /// The database file.
    path: PathBuf,
    /// The directory the database is in.
    dir: PathBuf,
}

impl Store {
    /// The default database location: `~/.stagehand/stagehand.db`.
    pub fn default_path() -> Result<PathBuf> {
        let home = std::env::home_dir().context("could not determine the home directory")?;
        Ok(home.join(".stagehand").join("stagehand.db"))
    }

    /// Open the database at `path`, creating it (and its parent directory) if
    /// needed, and bring its schema up to date.
    pub fn open(path: &Path) -> Result<Self> {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => PathBuf::from("."),
        };
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating directory {}", dir.display()))?;

        let mut conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        // The CLI and TUI may have the database open at the same time: wait
        // for locks instead of failing, and use WAL so readers don't block
        // the writer.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        migrate(&mut conn).with_context(|| format!("migrating database {}", path.display()))?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            dir,
        })
    }

    /// The database file this store was opened on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory the database is in, where stagehand keeps the rest of its
    /// state (by default `~/.stagehand`).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many rows this handle has changed since it was opened. A different
    /// number than before means something was written in between.
    pub fn changes(&self) -> u64 {
        self.conn.total_changes()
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
            "database schema version {current} is newer than this build of stagehand supports \
             ({latest}); upgrade stagehand"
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

    fn table_exists(store: &Store, table: &str) -> Result<bool> {
        let count: i64 = store.conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    #[test]
    fn creates_the_parent_directory_and_the_schema() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested").join("stagehand.db");

        let store = Store::open(&path)?;

        assert!(path.exists());
        assert!(table_exists(&store, "config")?);
        assert!(table_exists(&store, "services")?);
        assert!(table_exists(&store, "deployments")?);
        assert!(!table_exists(&store, "notes")?);
        Ok(())
    }

    #[test]
    fn reopening_keeps_data_and_schema_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stagehand.db");

        Store::open(&path)?.config_set("kept", "yes")?;
        let store = Store::open(&path)?;

        assert_eq!(store.config_get("kept")?.as_deref(), Some("yes"));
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
        let path = dir.path().join("stagehand.db");

        // A database as the first version left it: migration 1 only, with a
        // note in it.
        let conn = Connection::open(&path)?;
        conn.execute_batch(MIGRATIONS[0])?;
        conn.execute("INSERT INTO notes (text) VALUES ('old')", [])?;
        conn.pragma_update(None, "user_version", 1)?;
        drop(conn);

        let store = Store::open(&path)?;
        assert!(!table_exists(&store, "notes")?);
        store.config_set("custom", "value")?;
        assert_eq!(store.config_get("custom")?.as_deref(), Some("value"));
        Ok(())
    }

    #[test]
    fn moving_the_default_deployment_displaces_whoever_had_its_address() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stagehand.db");

        // A database from before migration 8: default on localhost, and two
        // deployments on the first two addresses.
        let conn = Connection::open(&path)?;
        for sql in &MIGRATIONS[..7] {
            conn.execute_batch(sql)?;
        }
        conn.execute_batch(
            "INSERT INTO deployments (name, ip) VALUES ('one', '127.42.0.1'), ('two', '127.42.0.2');",
        )?;
        conn.pragma_update(None, "user_version", 7)?;
        drop(conn);

        let store = Store::open(&path)?;
        let ips: Vec<(String, String)> = store
            .deployment_list()?
            .into_iter()
            .map(|deployment| (deployment.name, deployment.ip.to_string()))
            .collect();
        let expected = [
            ("default", "127.42.0.1"),
            ("one", "127.42.0.3"),
            ("two", "127.42.0.2"),
        ]
        .map(|(name, ip)| (name.to_string(), ip.to_string()));
        assert_eq!(ips, expected);
        Ok(())
    }

    #[test]
    fn two_handles_can_share_one_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stagehand.db");

        let a = Store::open(&path)?;
        let b = Store::open(&path)?;
        a.config_set("from-a", "1")?;
        b.config_set("from-b", "2")?;

        assert_eq!(a.config_get("from-b")?.as_deref(), Some("2"));
        assert_eq!(b.config_get("from-a")?.as_deref(), Some("1"));
        Ok(())
    }

    #[test]
    fn refuses_a_database_from_a_newer_build() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stagehand.db");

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
