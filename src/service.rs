//! Services: named units stagehand can start and stop. Each one lives in a git
//! repository on the local filesystem and has shell commands for starting and
//! stopping itself and the things it depends on.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Saved, Store};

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
    /// Port a reverse proxy exposes this service on. No two services share
    /// one.
    pub publish_port: Option<u16>,
}

/// Changes to apply with [`Store::service_set`]. `None` leaves a field as it
/// is. For the optional commands, an empty string clears the field; for the
/// publish port, `Some(None)` does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceUpdate {
    pub repo: Option<PathBuf>,
    pub deps_start: Option<String>,
    pub start: Option<String>,
    pub stop: Option<String>,
    pub deps_stop: Option<String>,
    pub publish_port: Option<Option<u16>>,
}

/// Names are hostname labels, because a service is published under its name.
pub fn validate_name(name: &str) -> Result<()> {
    crate::validate_label("service name", name)
}

/// Read a publish port as typed: empty means none, otherwise 1-65535.
pub fn parse_publish_port(text: &str) -> Result<Option<u16>> {
    match text.trim() {
        "" => Ok(None),
        text => match text.parse::<u16>() {
            Ok(port) if port != 0 => Ok(Some(port)),
            _ => bail!("publish port `{text}` is not a port number (1-65535)"),
        },
    }
}

const COLUMNS: &str = "name, repo, deps_start, start, stop, deps_stop, publish_port";

fn from_row(row: &Row) -> rusqlite::Result<Service> {
    Ok(Service {
        name: row.get(0)?,
        repo: PathBuf::from(row.get::<_, String>(1)?),
        deps_start: row.get(2)?,
        start: row.get(3)?,
        stop: row.get(4)?,
        deps_stop: row.get(5)?,
        publish_port: row.get(6)?,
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

        let publish_port = match update.publish_port {
            Some(port) => port,
            None => old.and_then(|s| s.publish_port),
        };
        if let Some(port) = publish_port {
            if port == 0 {
                bail!("the publish port can't be 0");
            }
            let taken_by: Option<String> = self
                .conn
                .query_row(
                    "SELECT name FROM services WHERE publish_port = ?1 AND name != ?2",
                    params![port, name],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(other) = taken_by {
                bail!("publish port {port} is already used by service `{other}`");
            }
        }

        let repo_text = repo
            .to_str()
            .with_context(|| format!("repo path {} is not valid UTF-8", repo.display()))?;
        self.conn.execute(
            &format!(
                "INSERT INTO services ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (name) DO UPDATE SET
                     repo = excluded.repo,
                     deps_start = excluded.deps_start,
                     start = excluded.start,
                     stop = excluded.stop,
                     deps_stop = excluded.deps_stop,
                     publish_port = excluded.publish_port"
            ),
            params![
                name,
                repo_text,
                deps_start,
                start,
                stop,
                deps_stop,
                publish_port
            ],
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
            let store = Store::open(&dir.path().join("stagehand.db"))?;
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
                publish_port: Some(Some(8080)),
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
                publish_port: Some(8080),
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
    fn publish_ports_are_optional_unique_and_clearable() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("api")?;
        fx.create("web")?;
        let set = |name, port| {
            fx.store.service_set(
                name,
                &ServiceUpdate {
                    publish_port: Some(port),
                    ..Default::default()
                },
            )
        };
        let port = |name| -> Result<Option<u16>> {
            Ok(fx.store.service_get(name)?.expect("exists").publish_port)
        };

        assert_eq!(port("api")?, None);
        set("api", Some(8080))?;
        // Saving again, or changing something else, keeps it.
        set("api", Some(8080))?;
        fx.store.service_set("api", &ServiceUpdate::default())?;
        assert_eq!(port("api")?, Some(8080));

        let err = set("web", Some(8080)).expect_err("port taken");
        assert!(format!("{err:#}").contains("already used by service `api`"));
        assert!(set("web", Some(0)).is_err());
        assert_eq!(port("web")?, None);

        set("api", None)?;
        set("web", Some(8080))?;
        assert_eq!(port("api")?, None);
        assert_eq!(port("web")?, Some(8080));
        Ok(())
    }

    #[test]
    fn parses_publish_ports() -> Result<()> {
        assert_eq!(parse_publish_port("")?, None);
        assert_eq!(parse_publish_port(" 3000 ")?, Some(3000));
        assert!(parse_publish_port("0").is_err());
        assert!(parse_publish_port("70000").is_err());
        assert!(parse_publish_port("http").is_err());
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
