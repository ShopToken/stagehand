//! Deployments: one running copy of the services, on its own loopback
//! address. Each deployment can pin any service to a branch; a service with
//! no branch recorded uses [`DEFAULT_BRANCH`].
//!
//! There is always a deployment called [`DEFAULT_NAME`] on [`DEFAULT_IP`],
//! the first of stagehand's addresses, which is reserved for it. It is
//! created by a migration and can't be deleted.
//!
//! stagehand never puts a deployment on 127.0.0.1 itself, because anything
//! else running on the machine may already be using its ports there. One can
//! be put there explicitly; [`address_warning`] says why that isn't
//! recommended.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};

use crate::{Saved, Store, loopback};

/// The branch a service is deployed from when the deployment doesn't name
/// one.
pub const DEFAULT_BRANCH: &str = "main";

/// Name of the deployment that always exists.
pub const DEFAULT_NAME: &str = "default";

/// Address of the deployment that always exists: the first of stagehand's
/// addresses, never given to another deployment. Keep in step with the
/// migration that puts it there.
pub const DEFAULT_IP: Ipv4Addr = Ipv4Addr::new(127, 42, 0, 1);

/// Why `ip` is a poor choice for a deployment, if it is one. Shown when
/// someone chooses it.
pub fn address_warning(ip: Ipv4Addr) -> Option<&'static str> {
    (ip == Ipv4Addr::LOCALHOST).then_some(
        "127.0.0.1 is not recommended for a deployment: it may conflict with other services \
         running on this machine",
    )
}

/// Environment variable that carries a deployment's address to every command
/// stagehand runs for it, so service commands can bind to it without naming it.
pub const IP_ENV: &str = "BASE_SERVICE_IP";

/// Environment variable that carries a deployment's name to every command
/// stagehand runs for it.
pub const NAME_ENV: &str = "DEPLOYMENT_NAME";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Stopped => "stopped",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Status {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        match text {
            "running" => Ok(Status::Running),
            "stopped" => Ok(Status::Stopped),
            other => bail!("unknown deployment status `{other}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployment {
    /// Unique name. Free to reuse once the deployment is deleted.
    pub name: String,
    /// The loopback address this deployment's services listen on. No two
    /// deployments share one.
    pub ip: Ipv4Addr,
    pub status: Status,
    /// Branches recorded for this deployment, by service name. Services not
    /// in here use [`DEFAULT_BRANCH`]; read through [`Deployment::branch`].
    pub branches: BTreeMap<String, String>,
}

impl Deployment {
    /// The branch `service` is deployed from: the recorded one, or
    /// [`DEFAULT_BRANCH`] when nothing is recorded.
    pub fn branch(&self, service: &str) -> &str {
        self.branches
            .get(service)
            .map(String::as_str)
            .unwrap_or(DEFAULT_BRANCH)
    }
}

/// Changes to apply with [`Store::deployment_set`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentUpdate {
    /// `None` keeps the current address, or for a new deployment picks the
    /// first free one.
    pub ip: Option<Ipv4Addr>,
    /// `(service, branch)` pairs to record. An empty branch removes the
    /// record, so the service goes back to [`DEFAULT_BRANCH`].
    pub branches: Vec<(String, String)>,
}

/// Names are hostname labels, because a deployment's services are published
/// under its name.
pub fn validate_name(name: &str) -> Result<()> {
    crate::validate_label("deployment name", name)
}

fn parse_ip(text: &str) -> Result<Ipv4Addr> {
    text.parse()
        .with_context(|| format!("stored deployment address `{text}` is not an IPv4 address"))
}

impl Store {
    /// The deployment called `name`, if there is one.
    pub fn deployment_get(&self, name: &str) -> Result<Option<Deployment>> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT ip, status FROM deployments WHERE name = ?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((ip, status)) = row else {
            return Ok(None);
        };

        let mut stmt = self
            .conn
            .prepare("SELECT service, branch FROM deployment_branches WHERE deployment = ?1")?;
        let branches = stmt
            .query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;

        Ok(Some(Deployment {
            name: name.to_string(),
            ip: parse_ip(&ip)?,
            status: status.parse()?,
            branches,
        }))
    }

    /// Every deployment: the default one first, then the rest sorted by name.
    pub fn deployment_list(&self) -> Result<Vec<Deployment>> {
        let mut deployments = BTreeMap::new();

        let mut stmt = self
            .conn
            .prepare("SELECT name, ip, status FROM deployments")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        for row in rows {
            let (name, ip, status): (String, String, String) = row?;
            let deployment = Deployment {
                name: name.clone(),
                ip: parse_ip(&ip)?,
                status: status.parse()?,
                branches: BTreeMap::new(),
            };
            deployments.insert(name, deployment);
        }

        let mut stmt = self
            .conn
            .prepare("SELECT deployment, service, branch FROM deployment_branches")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        for row in rows {
            let (name, service, branch): (String, String, String) = row?;
            if let Some(deployment) = deployments.get_mut(&name) {
                deployment.branches.insert(service, branch);
            }
        }

        let mut deployments: Vec<Deployment> = deployments.into_values().collect();
        // Stable, so the rest stay in name order.
        deployments.sort_by_key(|deployment| deployment.name != DEFAULT_NAME);
        Ok(deployments)
    }

    /// Create the deployment called `name`, or apply `update` to it if it
    /// already exists. A new deployment starts out stopped.
    pub fn deployment_set(&self, name: &str, update: &DeploymentUpdate) -> Result<Saved> {
        validate_name(name)?;
        let existing = self.deployment_get(name)?;
        let others: Vec<Deployment> = self
            .deployment_list()?
            .into_iter()
            .filter(|deployment| deployment.name != name)
            .collect();
        let pool = loopback::addresses();

        let ip = match (update.ip, &existing) {
            (Some(ip), _) => {
                // Localhost is never handed out, but can be asked for.
                let reserved = ip == DEFAULT_IP;
                if name == DEFAULT_NAME && !reserved && ip != Ipv4Addr::LOCALHOST {
                    bail!(
                        "the {DEFAULT_NAME} deployment uses {DEFAULT_IP} (or {}, if you insist)",
                        Ipv4Addr::LOCALHOST
                    );
                }
                if name != DEFAULT_NAME && reserved {
                    bail!("{ip} is reserved for the {DEFAULT_NAME} deployment");
                }
                if !pool.contains(&ip) && ip != Ipv4Addr::LOCALHOST {
                    bail!(
                        "{ip} is not one of stagehand's addresses ({} to {})",
                        pool[0],
                        pool[pool.len() - 1]
                    );
                }
                if let Some(other) = others.iter().find(|deployment| deployment.ip == ip) {
                    bail!("{ip} is already used by deployment `{}`", other.name);
                }
                ip
            }
            (None, Some(deployment)) => deployment.ip,
            (None, None) => pool
                .iter()
                .copied()
                .find(|ip| {
                    *ip != DEFAULT_IP && others.iter().all(|deployment| deployment.ip != *ip)
                })
                .context("every stagehand address is in use; delete a deployment to free one")?,
        };

        let mut branches = Vec::new();
        for (service, branch) in &update.branches {
            if self.service_get(service)?.is_none() {
                bail!("no service named `{service}`");
            }
            let branch = branch.trim();
            if branch.chars().any(char::is_whitespace) {
                bail!("branch `{branch}` for service `{service}` can't contain whitespace");
            }
            branches.push((service.as_str(), branch));
        }

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO deployments (name, ip) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET ip = excluded.ip",
            params![name, ip.to_string()],
        )?;
        for (service, branch) in branches {
            if branch.is_empty() {
                tx.execute(
                    "DELETE FROM deployment_branches WHERE deployment = ?1 AND service = ?2",
                    [name, service],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO deployment_branches (deployment, service, branch)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT (deployment, service) DO UPDATE SET branch = excluded.branch",
                    [name, service, branch],
                )?;
            }
        }
        tx.commit()?;

        Ok(if existing.is_some() {
            Saved::Updated
        } else {
            Saved::Created
        })
    }

    /// Record whether the deployment called `name` is running.
    pub fn deployment_set_status(&self, name: &str, status: Status) -> Result<()> {
        let updated = self.conn.execute(
            "UPDATE deployments SET status = ?1 WHERE name = ?2",
            [status.as_str(), name],
        )?;
        if updated == 0 {
            bail!("no deployment named `{name}`");
        }
        Ok(())
    }

    /// Delete the deployment called `name` and its recorded branches,
    /// freeing its name and address. Returns whether it existed. The default
    /// deployment can't be deleted, nor can one that is running.
    pub fn deployment_delete(&self, name: &str) -> Result<bool> {
        if name == DEFAULT_NAME {
            bail!("the {DEFAULT_NAME} deployment can't be deleted");
        }
        let running = self
            .deployment_get(name)?
            .is_some_and(|deployment| deployment.status == Status::Running);
        if running {
            bail!("deployment `{name}` is running: bring it down first");
        }
        let deleted = self
            .conn
            .execute("DELETE FROM deployments WHERE name = ?1", [name])?;
        Ok(deleted > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceUpdate;

    struct Fixture {
        dir: tempfile::TempDir,
        store: Store,
    }

    impl Fixture {
        /// A store with two services, `api` and `web`.
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let store = Store::open(&dir.path().join("stagehand.db"))?;
            let fx = Self { dir, store };
            fx.service("api")?;
            fx.service("web")?;
            Ok(fx)
        }

        fn service(&self, name: &str) -> Result<()> {
            let repo = self.dir.path().join(name);
            std::fs::create_dir_all(repo.join(".git"))?;
            let update = ServiceUpdate {
                repo: Some(repo),
                start: Some("run".into()),
                ..Default::default()
            };
            self.store.service_set(name, &update)?;
            Ok(())
        }

        fn create(&self, name: &str) -> Result<Deployment> {
            let saved = self
                .store
                .deployment_set(name, &DeploymentUpdate::default())?;
            assert_eq!(saved, Saved::Created);
            Ok(self.store.deployment_get(name)?.expect("just created"))
        }

        fn set_branch(&self, name: &str, service: &str, branch: &str) -> Result<Saved> {
            let update = DeploymentUpdate {
                ip: None,
                branches: vec![(service.into(), branch.into())],
            };
            self.store.deployment_set(name, &update)
        }
    }

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(127, 42, 0, last)
    }

    #[test]
    fn a_new_deployment_is_stopped_on_the_first_free_address() -> Result<()> {
        let fx = Fixture::new()?;

        let one = fx.create("one")?;
        let two = fx.create("two")?;

        // The first address is the default deployment's.
        assert_eq!((one.ip, one.status), (ip(2), Status::Stopped));
        assert_eq!(two.ip, ip(3));
        assert!(one.branches.is_empty());
        assert_eq!(fx.store.deployment_get("missing")?, None);
        Ok(())
    }

    #[test]
    fn a_service_without_a_recorded_branch_uses_main() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;

        assert_eq!(fx.set_branch("one", "api", "feature-x")?, Saved::Updated);

        let one = fx.store.deployment_get("one")?.expect("exists");
        assert_eq!(one.branch("api"), "feature-x");
        assert_eq!(one.branch("web"), "main");
        assert_eq!(one.branches.len(), 1);
        Ok(())
    }

    #[test]
    fn an_empty_branch_goes_back_to_main() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;
        fx.set_branch("one", "api", "feature-x")?;
        fx.set_branch("one", "api", "feature-y")?;
        assert_eq!(
            fx.store
                .deployment_get("one")?
                .expect("exists")
                .branch("api"),
            "feature-y"
        );

        fx.set_branch("one", "api", "")?;

        let one = fx.store.deployment_get("one")?.expect("exists");
        assert_eq!(one.branch("api"), "main");
        assert!(one.branches.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_unknown_services_and_bad_branches() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;

        assert!(fx.set_branch("one", "nope", "main").is_err());
        assert!(fx.set_branch("one", "api", "two words").is_err());
        assert!(
            fx.store
                .deployment_get("one")?
                .expect("exists")
                .branches
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn addresses_are_unique_and_from_stagehands_block() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;
        let with_ip = |name: &str, ip| {
            let update = DeploymentUpdate {
                ip: Some(ip),
                branches: Vec::new(),
            };
            fx.store.deployment_set(name, &update)
        };

        let taken = with_ip("two", ip(2)).expect_err("address in use");
        assert!(format!("{taken:#}").contains("already used by deployment `one`"));
        // The first address is reserved for the default deployment.
        let reserved = with_ip("two", ip(1)).expect_err("reserved");
        assert!(format!("{reserved:#}").contains("reserved for the default deployment"));
        assert!(with_ip("two", Ipv4Addr::new(127, 0, 0, 2)).is_err());
        assert!(with_ip("two", ip(11)).is_err());
        assert_eq!(fx.store.deployment_get("two")?, None);

        // Choosing a free address works, as does re-stating your own.
        assert_eq!(with_ip("two", ip(7))?, Saved::Created);
        assert_eq!(with_ip("two", ip(7))?, Saved::Updated);
        assert_eq!(with_ip("one", ip(3))?, Saved::Updated);
        assert_eq!(fx.store.deployment_get("one")?.expect("exists").ip, ip(3));
        Ok(())
    }

    #[test]
    fn runs_out_of_addresses_after_nine_more() -> Result<()> {
        let fx = Fixture::new()?;
        // The first address belongs to the default deployment.
        for n in 2..=loopback::ADDRESS_COUNT {
            fx.create(&format!("d{n}"))?;
        }

        let full = fx
            .store
            .deployment_set("one-too-many", &DeploymentUpdate::default());

        assert!(format!("{:#}", full.expect_err("pool is full")).contains("in use"));
        Ok(())
    }

    #[test]
    fn a_deleted_name_and_address_can_be_reused() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;
        fx.create("two")?;
        fx.set_branch("one", "api", "feature-x")?;

        assert!(fx.store.deployment_delete("one")?);
        assert!(!fx.store.deployment_delete("one")?);
        assert_eq!(fx.store.deployment_get("one")?, None);

        // Same name again: a fresh deployment on the freed address, with none
        // of the old one's branches.
        let again = fx.create("one")?;
        assert_eq!(again.ip, ip(2));
        assert!(again.branches.is_empty());
        Ok(())
    }

    #[test]
    fn deleting_a_service_drops_its_recorded_branches() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;
        fx.set_branch("one", "api", "feature-x")?;
        fx.set_branch("one", "web", "feature-y")?;

        fx.store.service_delete("api")?;

        let one = fx.store.deployment_get("one")?.expect("exists");
        assert_eq!(one.branches.keys().collect::<Vec<_>>(), ["web"]);
        Ok(())
    }

    #[test]
    fn status_can_be_recorded_and_survives_other_updates() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;

        fx.store.deployment_set_status("one", Status::Running)?;
        fx.set_branch("one", "api", "feature-x")?;

        let one = fx.store.deployment_get("one")?.expect("exists");
        assert_eq!(one.status, Status::Running);
        assert!(
            fx.store
                .deployment_set_status("missing", Status::Running)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn lists_sorted_by_name_with_branches() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("zeta")?;
        fx.create("alpha")?;
        fx.set_branch("zeta", "web", "feature-y")?;

        let list = fx.store.deployment_list()?;

        let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["default", "alpha", "zeta"]);
        assert_eq!(list[2].branch("web"), "feature-y");
        assert_eq!(list[1].branch("web"), "main");
        Ok(())
    }

    #[test]
    fn localhost_is_only_used_when_asked_for() -> Result<()> {
        let fx = Fixture::new()?;
        let with_ip = |name: &str, ip| {
            let update = DeploymentUpdate {
                ip: Some(ip),
                branches: Vec::new(),
            };
            fx.store.deployment_set(name, &update)
        };
        assert!(address_warning(Ipv4Addr::LOCALHOST).is_some());
        assert!(address_warning(ip(2)).is_none());

        // Asked for: allowed, for the default deployment or any other, but
        // only one at a time.
        assert_eq!(with_ip(DEFAULT_NAME, Ipv4Addr::LOCALHOST)?, Saved::Updated);
        let taken = with_ip("one", Ipv4Addr::LOCALHOST).expect_err("in use");
        assert!(format!("{taken:#}").contains("already used by deployment `default`"));

        // The default's own address stays reserved while it is away.
        assert!(with_ip("one", ip(1)).is_err());
        assert_eq!(fx.create("one")?.ip, ip(2));
        assert_eq!(with_ip(DEFAULT_NAME, DEFAULT_IP)?, Saved::Updated);

        assert_eq!(with_ip("one", Ipv4Addr::LOCALHOST)?, Saved::Updated);
        // Never handed out.
        for n in 3..=loopback::ADDRESS_COUNT {
            fx.create(&format!("d{n}"))?;
        }
        let all = fx.store.deployment_list()?;
        let on_localhost = all.iter().filter(|d| d.ip == Ipv4Addr::LOCALHOST).count();
        assert_eq!(on_localhost, 1);
        Ok(())
    }

    #[test]
    fn a_running_deployment_cant_be_deleted() -> Result<()> {
        let fx = Fixture::new()?;
        fx.create("one")?;
        fx.store.deployment_set_status("one", Status::Running)?;
        let err = fx.store.deployment_delete("one").expect_err("running");
        assert!(format!("{err:#}").contains("bring it down first"));

        fx.store.deployment_set_status("one", Status::Stopped)?;
        assert!(fx.store.deployment_delete("one")?);
        Ok(())
    }

    #[test]
    fn the_default_deployment_always_exists_on_the_first_address() -> Result<()> {
        assert_eq!(DEFAULT_IP, loopback::addresses()[0]);
        let fx = Fixture::new()?;

        let default = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");

        assert_eq!(default.ip, ip(1));
        assert_eq!(default.status, Status::Stopped);
        assert_eq!(default.branch("api"), "main");
        Ok(())
    }

    #[test]
    fn the_default_deployment_cant_be_deleted_or_moved() -> Result<()> {
        let fx = Fixture::new()?;
        let move_to = |ip| {
            let update = DeploymentUpdate {
                ip: Some(ip),
                branches: Vec::new(),
            };
            fx.store.deployment_set(DEFAULT_NAME, &update)
        };

        assert!(fx.store.deployment_delete(DEFAULT_NAME).is_err());
        assert!(move_to(ip(2)).is_err());
        // Re-stating its own address is fine.
        assert_eq!(move_to(DEFAULT_IP)?, Saved::Updated);
        assert_eq!(
            fx.store.deployment_get(DEFAULT_NAME)?.expect("built in").ip,
            DEFAULT_IP
        );
        Ok(())
    }

    #[test]
    fn the_default_deployment_records_branches_like_any_other() -> Result<()> {
        let fx = Fixture::new()?;

        assert_eq!(
            fx.set_branch(DEFAULT_NAME, "api", "feature-x")?,
            Saved::Updated
        );

        let default = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
        assert_eq!(default.branch("api"), "feature-x");
        assert_eq!(default.ip, DEFAULT_IP);
        Ok(())
    }

    #[test]
    fn rejects_bad_names() -> Result<()> {
        let fx = Fixture::new()?;
        let update = DeploymentUpdate::default();
        assert!(fx.store.deployment_set("", &update).is_err());
        assert!(fx.store.deployment_set("two words", &update).is_err());
        Ok(())
    }
}
