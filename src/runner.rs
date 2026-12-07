//! Running a deployment's services. Each service's commands run through
//! `/bin/sh` in a checkout of the service's repository (the one with the
//! deployment's branch, see [`crate::worktree`]), with the deployment's
//! address in the [`IP_ENV`] environment variable and its name in
//! [`NAME_ENV`].
//!
//! A started service runs in the background in its own process group, so it
//! outlives stagehand and can be stopped together with everything it
//! started. Its process id and output are kept next to the database, in
//! `deployments/<deployment>/<service>.pid` and `.log`.
//!
//! A running service follows its branch: [`deployment_set`] restarts it in
//! the new branch's checkout when the deployment's branch for it changes.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::daemon::Started;
use crate::deployment::{DEFAULT_BRANCH, Deployment, DeploymentUpdate, IP_ENV, NAME_ENV, Status};
use crate::service::Service;
use crate::{Saved, Store, loopback, worktree};

const SHELL: &str = "/bin/sh";
const KILL: &str = "/bin/kill";

/// How long a just-started service is watched for an immediate exit, such
/// as a command that doesn't exist.
const START_CHECK: Duration = Duration::from_millis(500);
/// How long a service gets to shut down before it is killed.
const STOP_WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// Fail unless the deployment's address exists on this machine, which it
/// does once `stagehand setup` has assigned it.
pub fn check_address(deployment: &Deployment) -> Result<()> {
    if !loopback::assigned()?.contains(&deployment.ip) {
        bail!(
            "address {} of deployment `{}` isn't assigned to this machine: run `stagehand setup`",
            deployment.ip,
            deployment.name
        );
    }
    Ok(())
}

fn state_file(store: &Store, deployment: &str, service: &str, extension: &str) -> PathBuf {
    store
        .dir()
        .join("deployments")
        .join(deployment)
        .join(format!("{service}.{extension}"))
}

/// Where the output of `service` in `deployment` is collected.
pub fn log_path(store: &Store, deployment: &str, service: &str) -> PathBuf {
    state_file(store, deployment, service, "log")
}

/// Variables a service's commands get from stagehand's own environment: the
/// ones that describe the user's session or how to reach nix and the
/// network, not any one repository.
const PASSED_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "TMPDIR",
    "TZ",
    "LANG",
    "SSH_AUTH_SOCK",
    "NIX_PATH",
    "NIX_PROFILES",
    "NIX_SSL_CERT_FILE",
    "NIX_REMOTE",
    "NIX_CONFIG",
    "NIX_USER_CONF_FILES",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];
/// As [`PASSED_ENV`], for whole families of variables.
const PASSED_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

const PATH_ENV: &str = "PATH";
/// Where the programs of a nix development shell live. `nix` itself is
/// found through a profile, outside the store.
const NIX_STORE: &str = "/nix/store";

/// The part of `vars`, stagehand's own environment, that a service's
/// commands are given.
///
/// Stagehand is often started inside one repository's development shell
/// (direnv or `nix develop`), whose variables mean something else to
/// another repository: a `PGPORT` passed along points a service at the
/// wrong database. So only the variables that aren't about a repository get
/// through, and `PATH` loses the entries a development shell added. Each
/// service sets up the rest itself.
fn service_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter_map(|(name, value)| {
            let known = name.to_str()?;
            if known == PATH_ENV {
                let kept: Vec<PathBuf> = std::env::split_paths(&value)
                    .filter(|dir| !dir.starts_with(NIX_STORE))
                    .collect();
                // Where every program comes from the store, as in a nix
                // build, there is nothing else to run commands with.
                if kept.is_empty() {
                    return Some((name, value));
                }
                // Joining only fails for an entry with a `:` in it, which
                // splitting can't produce.
                let value = std::env::join_paths(kept).unwrap_or(value);
                return Some((name, value));
            }
            let passed = PASSED_ENV.contains(&known)
                || PASSED_ENV_PREFIXES
                    .iter()
                    .any(|prefix| known.starts_with(prefix));
            passed.then_some((name, value))
        })
        .collect()
}

/// `command` set up to run for `deployment` in `checkout`, with the
/// environment [`service_env`] allows and the deployment's own variables.
fn shell(command: &str, deployment: &Deployment, checkout: &Path) -> Command {
    let mut shell = Command::new(SHELL);
    shell
        .arg("-c")
        .arg(command)
        .current_dir(checkout)
        .env_clear()
        .envs(service_env(std::env::vars_os()))
        .env(IP_ENV, deployment.ip.to_string())
        .env(NAME_ENV, &deployment.name);
    shell
}

/// Where the output of a command that is waited for goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// Straight to the terminal stagehand runs in.
    Terminal,
    /// To the service's log, for when the terminal is showing something else.
    Log,
}

/// The log of `service` in `deployment`, opened to add to.
fn open_log(store: &Store, deployment: &str, service: &str) -> Result<File> {
    let path = log_path(store, deployment, service);
    let dir = path.parent().expect("log files are in a directory");
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    File::options()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Run `command` and wait for it.
fn run(
    store: &Store,
    what: &str,
    command: &str,
    deployment: &Deployment,
    service: &Service,
    checkout: &Path,
    output: Output,
) -> Result<()> {
    let mut shell = shell(command, deployment, checkout);
    if output == Output::Log {
        let log = open_log(store, &deployment.name, &service.name)?;
        shell
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
    }
    let status = shell
        .status()
        .with_context(|| format!("running the {what} command of service `{}`", service.name))?;
    if !status.success() {
        bail!(
            "the {what} command of service `{}` failed ({status}): {command}",
            service.name
        );
    }
    Ok(())
}

/// Run the service's dependency start command, if it has one, and wait for
/// it to finish. Returns whether there was one.
pub fn deps_start(
    store: &Store,
    deployment: &Deployment,
    service: &Service,
    checkout: &Path,
    output: Output,
) -> Result<bool> {
    match &service.deps_start {
        Some(command) => {
            let what = "deps start";
            run(store, what, command, deployment, service, checkout, output).map(|()| true)
        }
        None => Ok(false),
    }
}

/// Whether any process of the group led by `pid` is still alive.
fn group_alive(pid: u32) -> bool {
    Command::new(KILL)
        .args(["-0", &format!("-{pid}")])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn signal_group(pid: u32, signal: &str) {
    let _ = Command::new(KILL)
        .args([&format!("-{signal}"), &format!("-{pid}")])
        .stderr(Stdio::null())
        .status();
}

/// The process id `service` was started with in `deployment`, if it (or
/// anything it started) is still running.
pub fn running(store: &Store, deployment: &str, service: &str) -> Option<u32> {
    let text = std::fs::read_to_string(state_file(store, deployment, service, "pid")).ok()?;
    let pid: u32 = text.trim().parse().ok()?;
    group_alive(pid).then_some(pid)
}

/// How a deployment is really doing: whether it was brought up, set against
/// how many of its services are actually running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Up, with every service running.
    Running,
    /// Up, but only `running` of its `total` services are running.
    Degraded { running: usize, total: usize },
    /// Down, with nothing running.
    Stopped,
    /// Down, but `running` of its `total` services are still running.
    Partial { running: usize, total: usize },
}

impl std::fmt::Display for Health {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Health::Running => f.write_str("running"),
            Health::Stopped => f.write_str("stopped"),
            Health::Degraded { running, total } => write!(f, "degraded {running}/{total}"),
            Health::Partial { running, total } => write!(f, "partial {running}/{total}"),
        }
    }
}

/// The health of `deployment`, given every service.
pub fn health(store: &Store, deployment: &Deployment, services: &[Service]) -> Health {
    let total = services.len();
    let running = services
        .iter()
        .filter(|service| self::running(store, &deployment.name, &service.name).is_some())
        .count();
    match deployment.status {
        Status::Running if running == total => Health::Running,
        Status::Running => Health::Degraded { running, total },
        Status::Stopped if running == 0 => Health::Stopped,
        Status::Stopped => Health::Partial { running, total },
    }
}

/// Bring the recorded status of the deployment called `name` in line with
/// its services, after only some of them were started or stopped: running
/// once every service is, stopped once none is, and otherwise left as it
/// was (which [`health`] then shows as degraded or partial).
pub fn settle_status(store: &Store, name: &str) -> Result<()> {
    let services = store.service_list()?;
    let running = services
        .iter()
        .filter(|service| self::running(store, name, &service.name).is_some())
        .count();
    if services.is_empty() {
        return Ok(());
    }
    if running == services.len() {
        store.deployment_set_status(name, Status::Running)?;
    } else if running == 0 {
        store.deployment_set_status(name, Status::Stopped)?;
    }
    Ok(())
}

/// Start `service` for `deployment` in the background, in `checkout`, unless
/// it is already running. Fails if the command exits straight away.
pub fn start(
    store: &Store,
    deployment: &Deployment,
    service: &Service,
    checkout: &Path,
) -> Result<Started> {
    if running(store, &deployment.name, &service.name).is_some() {
        return Ok(Started::AlreadyRunning);
    }
    let log_path = log_path(store, &deployment.name, &service.name);
    let log = open_log(store, &deployment.name, &service.name)?;

    let mut child = shell(&service.start, deployment, checkout)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group: not stopped with stagehand, and stoppable
        // as a whole.
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting service `{}`", service.name))?;
    let pid_path = state_file(store, &deployment.name, &service.name, "pid");
    std::fs::write(&pid_path, child.id().to_string())
        .with_context(|| format!("writing {}", pid_path.display()))?;

    let deadline = Instant::now() + START_CHECK;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            // Something it left in the background still counts as started.
            if group_alive(child.id()) {
                break;
            }
            let _ = std::fs::remove_file(&pid_path);
            bail!(
                "service `{}` exited as soon as it started ({status}); see {}",
                service.name,
                log_path.display()
            );
        }
        sleep(POLL);
    }
    Ok(Started::Started)
}

/// Stop `service` in `deployment`: run its stop command (in `checkout`) if it has one, then
/// end whatever is left of the processes it was started with. Its
/// dependencies are left running. Returns whether anything was stopped.
pub fn stop(
    store: &Store,
    deployment: &Deployment,
    service: &Service,
    checkout: &Path,
    output: Output,
) -> Result<bool> {
    let pid = running(store, &deployment.name, &service.name);
    let mut stopped = pid.is_some();
    if let Some(command) = &service.stop {
        run(
            store, "stop", command, deployment, service, checkout, output,
        )?;
        stopped = true;
    }
    if let Some(pid) = pid {
        signal_group(pid, "TERM");
        let deadline = Instant::now() + STOP_WAIT;
        while group_alive(pid) {
            if Instant::now() > deadline {
                signal_group(pid, "KILL");
                break;
            }
            sleep(POLL);
        }
    }
    let _ = std::fs::remove_file(state_file(store, &deployment.name, &service.name, "pid"));
    Ok(stopped)
}

/// A service that [`deployment_set`] moved to another branch while it was
/// running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restarted {
    pub service: String,
    pub branch: String,
    /// The checkout it now runs in.
    pub checkout: PathBuf,
}

/// [`Store::deployment_set`], with running services following their branch:
/// one whose branch changes is stopped in the checkout it was started in and
/// started again, dependencies first, in the checkout of its new branch.
/// Services that aren't running are left alone.
///
/// The new checkouts are found, or made, before anything is saved or
/// stopped, so a branch that can't be checked out changes nothing. A restart
/// that fails is an error, but by then the update is saved.
pub fn deployment_set(
    store: &Store,
    name: &str,
    update: &DeploymentUpdate,
    output: Output,
) -> Result<(Saved, Vec<Restarted>)> {
    let mut moves = Vec::new();
    let current = store.deployment_get(name)?;
    if let Some(current) = &current {
        // By service, so the last branch given for one is the one that counts.
        let branches: BTreeMap<&str, &str> = update
            .branches
            .iter()
            .map(|(service, branch)| (service.as_str(), branch.trim()))
            .collect();
        for (service, branch) in branches {
            let branch = if branch.is_empty() {
                DEFAULT_BRANCH
            } else {
                branch
            };
            let old = current.branch(service);
            if branch == old || running(store, name, service).is_none() {
                continue;
            }
            let Some(service) = store.service_get(service)? else {
                continue;
            };
            let (checkout, _) = worktree::ensure(store, &service, branch).with_context(|| {
                format!(
                    "service `{}` is running, and can't be moved to branch `{branch}`",
                    service.name
                )
            })?;
            let old_checkout = worktree::find(&service.repo, old)
                .ok()
                .flatten()
                .unwrap_or_else(|| service.repo.clone());
            moves.push((service, branch.to_string(), old_checkout, checkout));
        }
    }

    let saved = store.deployment_set(name, update)?;
    let mut restarted = Vec::new();
    if let Some(current) = &current {
        let updated = store.deployment_get(name)?.expect("just saved");
        for (service, branch, old_checkout, checkout) in moves {
            let restart = || -> Result<()> {
                stop(store, current, &service, &old_checkout, output)?;
                deps_start(store, &updated, &service, &checkout, output)?;
                start(store, &updated, &service, &checkout)?;
                Ok(())
            };
            restart().with_context(|| {
                format!(
                    "{name} was updated, but service `{}` could not be restarted on branch \
                     `{branch}`",
                    service.name
                )
            })?;
            restarted.push(Restarted {
                service: service.name,
                branch,
                checkout,
            });
        }
    }
    Ok((saved, restarted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::DEFAULT_NAME;
    use crate::service::ServiceUpdate;

    fn passed(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
        service_env(
            vars.iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        )
        .into_iter()
        .map(|(name, value)| {
            (
                name.into_string().expect("was a str"),
                value.into_string().expect("was a str"),
            )
        })
        .collect()
    }

    #[test]
    fn a_service_isnt_given_another_repositorys_variables() {
        let env = passed(&[
            ("HOME", "/Users/me"),
            ("LC_ALL", "en_US.UTF-8"),
            ("NIX_SSL_CERT_FILE", "/etc/ssl/cert.pem"),
            ("PGPORT", "5434"),
            ("DIRENV_DIR", "-/Users/me/dev/other"),
            ("DIRENV_DIFF", "abc"),
            ("NIX_CFLAGS_COMPILE", "-isystem /nix/store/abc/include"),
            ("DATABASE_URL", "postgres://localhost:5434/other"),
        ]);
        let names: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(names, ["HOME", "LC_ALL", "NIX_SSL_CERT_FILE"]);
        assert_eq!(env["HOME"], "/Users/me");
    }

    #[test]
    fn a_services_path_has_no_development_shell_programs() {
        let env = passed(&[(
            "PATH",
            "/nix/store/abc-postgresql-16/bin:/Users/me/.nix-profile/bin:\
             /nix/var/nix/profiles/default/bin:/nix/store/def-svc/bin:/usr/bin:/bin",
        )]);
        assert_eq!(
            env["PATH"],
            "/Users/me/.nix-profile/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin"
        );
    }

    #[test]
    fn a_path_of_only_store_programs_is_kept() {
        let path = "/nix/store/abc-coreutils/bin:/nix/store/def-git/bin";
        assert_eq!(passed(&[("PATH", path)])["PATH"], path);
    }

    #[test]
    fn commands_run_without_stagehands_other_variables() -> Result<()> {
        let fixture = Fixture::new()?;
        let output = shell("env", &fixture.deployment, fixture.dir.path()).output()?;
        let output = String::from_utf8(output.stdout)?;
        let names: Vec<&str> = output
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .collect();
        assert!(names.contains(&IP_ENV) && names.contains(&NAME_ENV));
        // Cargo sets these for the tests; a service must not see them.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(!names.iter().any(|name| name.starts_with("CARGO")));
        Ok(())
    }

    struct Fixture {
        dir: tempfile::TempDir,
        store: Store,
        deployment: Deployment,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let store = Store::open(&dir.path().join("state").join("stagehand.db"))?;
            let deployment = store.deployment_get(DEFAULT_NAME)?.expect("always exists");
            Ok(Self {
                dir,
                store,
                deployment,
            })
        }

        fn service(&self, name: &str, update: ServiceUpdate) -> Result<Service> {
            let repo = self.dir.path().join(name);
            std::fs::create_dir_all(repo.join(".git"))?;
            self.store.service_set(
                name,
                &ServiceUpdate {
                    repo: Some(repo),
                    ..update
                },
            )?;
            Ok(self.store.service_get(name)?.expect("just created"))
        }
    }

    #[test]
    fn starts_in_the_repo_with_the_address_and_stops_again() -> Result<()> {
        let fx = Fixture::new()?;
        let service = fx.service(
            "api",
            ServiceUpdate {
                start: Some(format!("echo \"$PWD ${IP_ENV} ${NAME_ENV}\"; sleep 30")),
                ..Default::default()
            },
        )?;

        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), None);
        assert_eq!(
            start(&fx.store, &fx.deployment, &service, &service.repo)?,
            Started::Started
        );
        assert!(running(&fx.store, DEFAULT_NAME, "api").is_some());
        assert_eq!(
            start(&fx.store, &fx.deployment, &service, &service.repo)?,
            Started::AlreadyRunning
        );
        let log = std::fs::read_to_string(log_path(&fx.store, DEFAULT_NAME, "api"))?;
        let repo = service.repo.display().to_string();
        assert_eq!(
            log.trim(),
            format!("{repo} {} {DEFAULT_NAME}", fx.deployment.ip)
        );

        assert!(stop(
            &fx.store,
            &fx.deployment,
            &service,
            &service.repo,
            Output::Terminal
        )?);
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), None);
        assert!(!stop(
            &fx.store,
            &fx.deployment,
            &service,
            &service.repo,
            Output::Terminal
        )?);
        Ok(())
    }

    #[test]
    fn health_sets_the_recorded_status_against_what_is_running() -> Result<()> {
        let fx = Fixture::new()?;
        let update = |start: &str| ServiceUpdate {
            start: Some(start.into()),
            ..Default::default()
        };
        let api = fx.service("api", update("sleep 30"))?;
        let web = fx.service("web", update("sleep 30"))?;
        let services = [api.clone(), web.clone()];
        let health = |status| -> Result<Health> {
            fx.store.deployment_set_status(DEFAULT_NAME, status)?;
            let deployment = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
            Ok(super::health(&fx.store, &deployment, &services))
        };

        assert_eq!(health(Status::Stopped)?, Health::Stopped);
        assert_eq!(
            health(Status::Running)?,
            Health::Degraded {
                running: 0,
                total: 2
            }
        );

        start(&fx.store, &fx.deployment, &api, &api.repo)?;
        let one = Health::Partial {
            running: 1,
            total: 2,
        };
        assert_eq!(health(Status::Stopped)?, one);
        assert_eq!(one.to_string(), "partial 1/2");
        assert_eq!(
            health(Status::Running)?.to_string(),
            "degraded 1/2".to_string()
        );

        start(&fx.store, &fx.deployment, &web, &web.repo)?;
        assert_eq!(health(Status::Running)?, Health::Running);

        stop(&fx.store, &fx.deployment, &api, &api.repo, Output::Log)?;
        stop(&fx.store, &fx.deployment, &web, &web.repo, Output::Log)?;
        Ok(())
    }

    #[test]
    fn status_settles_once_every_service_or_none_is_running() -> Result<()> {
        let fx = Fixture::new()?;
        let update = || ServiceUpdate {
            start: Some("sleep 30".into()),
            ..Default::default()
        };
        let api = fx.service("api", update())?;
        let web = fx.service("web", update())?;
        let status = || -> Result<Status> {
            settle_status(&fx.store, DEFAULT_NAME)?;
            let deployment = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
            Ok(deployment.status)
        };

        // Some running: whatever was recorded stays.
        start(&fx.store, &fx.deployment, &api, &api.repo)?;
        assert_eq!(status()?, Status::Stopped);
        start(&fx.store, &fx.deployment, &web, &web.repo)?;
        assert_eq!(status()?, Status::Running);
        stop(&fx.store, &fx.deployment, &api, &api.repo, Output::Log)?;
        assert_eq!(status()?, Status::Running);
        stop(&fx.store, &fx.deployment, &web, &web.repo, Output::Log)?;
        assert_eq!(status()?, Status::Stopped);
        Ok(())
    }

    #[test]
    fn a_command_that_exits_at_once_is_an_error() -> Result<()> {
        let fx = Fixture::new()?;
        let service = fx.service(
            "api",
            ServiceUpdate {
                start: Some("no-such-command-here".into()),
                ..Default::default()
            },
        )?;

        let err = start(&fx.store, &fx.deployment, &service, &service.repo).expect_err("exits");
        assert!(format!("{err:#}").contains("exited as soon as it started"));
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), None);
        Ok(())
    }

    #[test]
    fn runs_the_deps_and_stop_commands_when_there_are_some() -> Result<()> {
        let fx = Fixture::new()?;
        let plain = fx.service(
            "plain",
            ServiceUpdate {
                start: Some("sleep 30".into()),
                ..Default::default()
            },
        )?;
        let full = fx.service(
            "full",
            ServiceUpdate {
                start: Some("sleep 30".into()),
                deps_start: Some(format!("echo \"${IP_ENV} ${NAME_ENV}\" > deps-started")),
                stop: Some("touch stop-ran".into()),
                ..Default::default()
            },
        )?;

        assert!(!deps_start(
            &fx.store,
            &fx.deployment,
            &plain,
            &plain.repo,
            Output::Terminal
        )?);
        assert!(deps_start(
            &fx.store,
            &fx.deployment,
            &full,
            &full.repo,
            Output::Terminal
        )?);
        let marker = std::fs::read_to_string(full.repo.join("deps-started"))?;
        assert_eq!(
            marker.trim(),
            format!("{} {DEFAULT_NAME}", fx.deployment.ip)
        );

        start(&fx.store, &fx.deployment, &full, &full.repo)?;
        assert!(stop(
            &fx.store,
            &fx.deployment,
            &full,
            &full.repo,
            Output::Terminal
        )?);
        assert!(full.repo.join("stop-ran").exists());
        assert_eq!(running(&fx.store, DEFAULT_NAME, "full"), None);
        Ok(())
    }

    #[test]
    fn a_failing_deps_command_is_an_error() -> Result<()> {
        let fx = Fixture::new()?;
        let service = fx.service(
            "api",
            ServiceUpdate {
                start: Some("sleep 30".into()),
                deps_start: Some("exit 3".into()),
                ..Default::default()
            },
        )?;
        assert!(
            deps_start(
                &fx.store,
                &fx.deployment,
                &service,
                &service.repo,
                Output::Terminal
            )
            .is_err()
        );
        Ok(())
    }

    /// A fixture whose `api` service is in a real repository with one
    /// commit on `main` and a second branch, `feature-x`. Its start command
    /// logs the branch it runs on and its stop command leaves a marker in
    /// the checkout it ran in.
    fn branching_fixture() -> Result<(Fixture, Service)> {
        use crate::worktree::git;

        let fx = Fixture::new()?;
        let repo = fx.dir.path().join("api");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "--quiet", "--initial-branch=main"])?;
        git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "first",
            ],
        )?;
        git(&repo, &["branch", "feature-x"])?;
        let service = fx.service(
            "api",
            ServiceUpdate {
                start: Some("git rev-parse --abbrev-ref HEAD; sleep 30".into()),
                deps_start: Some("echo deps".into()),
                stop: Some("touch stop-ran".into()),
                ..Default::default()
            },
        )?;
        Ok((fx, service))
    }

    fn branch_update(branch: &str) -> DeploymentUpdate {
        DeploymentUpdate {
            branches: vec![("api".into(), branch.into())],
            ..Default::default()
        }
    }

    #[test]
    fn a_running_service_is_restarted_on_its_new_branch() -> Result<()> {
        let (fx, service) = branching_fixture()?;
        start(&fx.store, &fx.deployment, &service, &service.repo)?;
        let before = running(&fx.store, DEFAULT_NAME, "api").expect("started");

        let update = branch_update("feature-x");
        let (saved, restarted) = deployment_set(&fx.store, DEFAULT_NAME, &update, Output::Log)?;
        assert_eq!(saved, Saved::Updated);
        let [restart] = restarted.as_slice() else {
            panic!("expected one restart, got {restarted:?}");
        };
        assert_eq!(restart.service, "api");
        assert_eq!(restart.branch, "feature-x");
        assert_ne!(restart.checkout, service.repo);

        // Stopped where it was started, started again somewhere else.
        assert!(service.repo.join("stop-ran").exists());
        assert!(!restart.checkout.join("stop-ran").exists());
        let after = running(&fx.store, DEFAULT_NAME, "api").expect("restarted");
        assert_ne!(before, after);
        let log = std::fs::read_to_string(log_path(&fx.store, DEFAULT_NAME, "api"))?;
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            ["main", "deps", "feature-x"]
        );

        // Saving the same branch again restarts nothing.
        let (_, restarted) = deployment_set(&fx.store, DEFAULT_NAME, &update, Output::Log)?;
        assert!(restarted.is_empty());
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), Some(after));

        let deployment = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
        stop(
            &fx.store,
            &deployment,
            &service,
            &restart.checkout,
            Output::Log,
        )?;
        Ok(())
    }

    #[test]
    fn a_stopped_service_only_has_its_branch_recorded() -> Result<()> {
        let (fx, service) = branching_fixture()?;
        let update = branch_update("feature-x");
        let (_, restarted) = deployment_set(&fx.store, DEFAULT_NAME, &update, Output::Log)?;
        assert!(restarted.is_empty());
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), None);
        assert_eq!(crate::worktree::find(&service.repo, "feature-x")?, None);
        let deployment = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
        assert_eq!(deployment.branch("api"), "feature-x");
        Ok(())
    }

    #[test]
    fn a_branch_that_cant_be_checked_out_leaves_a_running_service_alone() -> Result<()> {
        let (fx, service) = branching_fixture()?;
        start(&fx.store, &fx.deployment, &service, &service.repo)?;
        let before = running(&fx.store, DEFAULT_NAME, "api");

        let update = branch_update("no-such-branch");
        assert!(deployment_set(&fx.store, DEFAULT_NAME, &update, Output::Log).is_err());
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), before);
        let deployment = fx.store.deployment_get(DEFAULT_NAME)?.expect("built in");
        assert_eq!(deployment.branch("api"), "main");

        stop(
            &fx.store,
            &fx.deployment,
            &service,
            &service.repo,
            Output::Log,
        )?;
        Ok(())
    }
}
