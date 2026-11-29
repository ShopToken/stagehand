//! Services: named units maestro can start and stop. Each one lives in a git
//! repository on the local filesystem and has shell commands for starting and
//! stopping itself and the things it depends on.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Row, params};

use crate::Store;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Unique name.
    pub name: String,
    /// Absolute path to the root of the service's git repository.
    pub repo: PathBuf,
    /// Starts the service's dependencies; run before `start`.
    pub deps_start: Option<String>,
    /// Starts the service.
    pub start: String,
    /// Stops the service.
    pub stop: Option<String>,
    /// Stops the service's dependencies; run after `stop`.
    pub deps_stop: Option<String>,
}

/// Changes to apply with [`Store::service_set`]. `None` leaves a field as it
/// is. For the optional commands, an empty string clears the field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceUpdate {
    pub repo: Option<PathBuf>,
    pub deps_start: Option<String>,
    pub start: Option<String>,
    pub stop: Option<String>,
    pub deps_stop: Option<String>,
}

/// What [`Store::service_set`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    Created,
    Updated,
}

/// Names must be non-empty and contain no whitespace.
pub fn validate_name(name: &str) -> Result<()> {
    crate::validate_name("service name", name)
}

const COLUMNS: &str = "name, repo, deps_start, start, stop, deps_stop";

fn from_row(row: &Row) -> rusqlite::Result<Service> {
    Ok(Service {
        name: row.get(0)?,
        repo: PathBuf::from(row.get::<_, String>(1)?),
        deps_start: row.get(2)?,
        start: row.get(3)?,
        stop: row.get(4)?,
        deps_stop: row.get(5)?,
    })
}

/// Turn a user-supplied path into the absolute path of a git repository
/// root, or explain why it isn't one.
fn resolve_repo(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("the repo path can't be empty");
    }
    // The shell expands `~` for the CLI; do the same for paths typed into
    // the TUI.
    let expanded = match path.strip_prefix("~") {
        Ok(rest) => std::env::home_dir()
            .context("could not determine the home directory")?
            .join(rest),
        Err(_) => path.to_path_buf(),
    };
    let repo = expanded
        .canonicalize()
        .with_context(|| format!("repo path {}", expanded.display()))?;
    if !repo.is_dir() {
        bail!("repo path {} is not a directory", repo.display());
    }
    if !repo.join(".git").exists() {
        bail!(
            "{} is not the root of a git repository (no .git there)",
            repo.display()
        );
    }
    Ok(repo)
}

/// The new value of an optional command: an empty update clears it, no
/// update keeps the old value.
fn merge_optional(update: &Option<String>, old: Option<&String>) -> Option<String> {
    match update {
        Some(command) if command.trim().is_empty() => None,
        Some(command) => Some(command.clone()),
        None => old.cloned(),
    }
}

impl Store {
    /// The service called `name`, if there is one.
    pub fn service_get(&self, name: &str) -> Result<Option<Service>> {
        let service = self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM services WHERE name = ?1"),
                [name],
                from_row,
            )
            .optional()?;
        Ok(service)
    }

    /// Create the service called `name`, or apply `update` to it if it
    /// already exists. A new service needs at least a repo and a start
    /// command.
    pub fn service_set(&self, name: &str, update: &ServiceUpdate) -> Result<Saved> {
        validate_name(name)?;
        let existing = self.service_get(name)?;

        let repo = match (&update.repo, &existing) {
            (Some(path), _) => resolve_repo(path)?,
            (None, Some(service)) => service.repo.clone(),
            (None, None) => bail!("a new service needs a repo"),
        };
        let start = match (&update.start, &existing) {
            (Some(command), _) if command.trim().is_empty() => {
                bail!("the start command can't be empty")
            }
            (Some(command), _) => command.clone(),
            (None, Some(service)) => service.start.clone(),
            (None, None) => bail!("a new service needs a start command"),
        };
        let old = existing.as_ref();
        let deps_start =
            merge_optional(&update.deps_start, old.and_then(|s| s.deps_start.as_ref()));
        let stop = merge_optional(&update.stop, old.and_then(|s| s.stop.as_ref()));
        let deps_stop = merge_optional(&update.deps_stop, old.and_then(|s| s.deps_stop.as_ref()));

        let repo_text = repo
            .to_str()
            .with_context(|| format!("repo path {} is not valid UTF-8", repo.display()))?;
        self.conn.execute(
            &format!(
                "INSERT INTO services ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (name) DO UPDATE SET
                     repo = excluded.repo,
                     deps_start = excluded.deps_start,
                     start = excluded.start,
                     stop = excluded.stop,
                     deps_stop = excluded.deps_stop"
            ),
            params![name, repo_text, deps_start, start, stop, deps_stop],
        )?;
        Ok(if existing.is_some() {
            Saved::Updated
        } else {
            Saved::Created
        })
    }

    /// Delete the service called `name`. Returns whether it existed.
    pub fn service_delete(&self, name: &str) -> Result<bool> {
        let deleted = self
            .conn
            .execute("DELETE FROM services WHERE name = ?1", [name])?;
        Ok(deleted > 0)
    }

    /// Every service, sorted by name.
    pub fn service_list(&self) -> Result<Vec<Service>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM services ORDER BY name"))?;
        let services = stmt
            .query_map([], from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(services)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        store: Store,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let store = Store::open(&dir.path().join("maestro.db"))?;
            Ok(Self { dir, store })
        }

        /// A directory that looks like a git repository root.
        fn repo(&self, name: &str) -> Result<PathBuf> {
            let path = self.dir.path().join(name);
            std::fs::create_dir_all(path.join(".git"))?;
            Ok(path)
        }

        fn create(&self, name: &str) -> Result<PathBuf> {
            let repo = self.repo(name)?;
            let update = ServiceUpdate {
                repo: Some(repo.clone()),
                start: Some("cargo run".into()),
                ..Default::default()
            };
            assert_eq!(self.store.service_set(name, &update)?, Saved::Created);
            Ok(repo)
        }
    }

    #[test]
    fn creates_and_reads_back_a_service() -> Result<()> {
        let fx = Fixture::new()?;
        let repo = fx.repo("api")?;

        let saved = fx.store.service_set(
            "api",
            &ServiceUpdate {
                repo: Some(repo.clone()),
                deps_start: Some("docker compose up -d".into()),
                start: Some("cargo run".into()),
                stop: Some("pkill api".into()),
                deps_stop: Some("docker compose down".into()),
            },
        )?;

        assert_eq!(saved, Saved::Created);
        assert_eq!(
            fx.store.service_get("api")?,
            Some(Service {
                name: "api".into(),
                repo: repo.canonicalize()?,
                deps_start: Some("docker compose up -d".into()),
                start: "cargo run".into(),
                stop: Some("pkill api".into()),
                deps_stop: Some("docker compose down".into()),
            })
        );
        assert_eq!(fx.store.service_get("missing")?, None);
        Ok(())
    }

    #[test]
    fn update_changes_only_the_given_fields() -> Result<()> {
        let fx = Fixture::new()?;
        let repo = fx.create("api")?;

        let saved = fx.store.service_set(
            "api",
            &ServiceUpdate {
                stop: Some("pkill api".into()),
                ..Default::default()
            },
        )?;

        assert_eq!(saved, Saved::Updated);
        let service = fx.store.service_get("api")?.expect("exists");
        assert_eq!(service.repo, repo.canonicalize()?);
        assert_eq!(service.start, "cargo run");
        assert_eq!(service.stop.as_deref(), Some("pkill api"));
        assert_eq!(fx.store.service_list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn an_empty_value_clears_an_optional_command_but_not_start() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("api")?;
        let set = |update| fx.store.service_set("api", &update);

        set(ServiceUpdate {
            stop: Some("pkill api".into()),
            ..Default::default()
        })?;
        set(ServiceUpdate {
            stop: Some(String::new()),
            ..Default::default()
        })?;
        assert_eq!(fx.store.service_get("api")?.expect("exists").stop, None);

        let cleared_start = set(ServiceUpdate {
            start: Some("  ".into()),
            ..Default::default()
        });
        assert!(cleared_start.is_err());
        Ok(())
    }

    #[test]
    fn a_new_service_needs_a_repo_and_a_start_command() -> Result<()> {
        let fx = Fixture::new()?;
        let repo = fx.repo("api")?;

        let no_repo = fx.store.service_set(
            "api",
            &ServiceUpdate {
                start: Some("cargo run".into()),
                ..Default::default()
            },
        );
        let no_start = fx.store.service_set(
            "api",
            &ServiceUpdate {
                repo: Some(repo),
                ..Default::default()
            },
        );

        assert!(no_repo.is_err());
        assert!(no_start.is_err());
        assert!(fx.store.service_list()?.is_empty());
        Ok(())
    }

    #[test]
    fn the_repo_must_be_an_existing_git_repository_root() -> Result<()> {
        let fx = Fixture::new()?;
        let plain_dir = fx.dir.path().join("not-a-repo");
        std::fs::create_dir(&plain_dir)?;
        let try_repo = |path: PathBuf| {
            fx.store.service_set(
                "api",
                &ServiceUpdate {
                    repo: Some(path),
                    start: Some("cargo run".into()),
                    ..Default::default()
                },
            )
        };

        let err = try_repo(plain_dir).expect_err("not a repo");
        assert!(format!("{err:#}").contains("not the root of a git repository"));
        assert!(try_repo(fx.dir.path().join("does-not-exist")).is_err());
        assert!(try_repo(PathBuf::new()).is_err());
        Ok(())
    }

    #[test]
    fn lists_sorted_by_name_and_deletes() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("web")?;
        fx.create("api")?;

        let names: Vec<String> = fx
            .store
            .service_list()?
            .into_iter()
            .map(|service| service.name)
            .collect();
        assert_eq!(names, ["api", "web"]);

        assert!(fx.store.service_delete("api")?);
        assert!(!fx.store.service_delete("api")?);
        assert_eq!(fx.store.service_get("api")?, None);
        assert_eq!(fx.store.service_list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn rejects_bad_names() -> Result<()> {
        let fx = Fixture::new()?;
        let repo = fx.repo("api")?;
        let update = ServiceUpdate {
            repo: Some(repo),
            start: Some("cargo run".into()),
            ..Default::default()
        };
        assert!(fx.store.service_set("", &update).is_err());
        assert!(fx.store.service_set("two words", &update).is_err());
        Ok(())
    }
}
