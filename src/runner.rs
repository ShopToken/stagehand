//! Running a deployment's services. Each service's commands run through
//! `/bin/sh` in a checkout of the service's repository (the one with the
//! deployment's branch, see [`crate::worktree`]), with the deployment's
//! address in the [`IP_ENV`] environment variable.
//!
//! A started service runs in the background in its own process group, so it
//! outlives stagehand and can be stopped together with everything it
//! started. Its process id and output are kept next to the database, in
//! `deployments/<deployment>/<service>.pid` and `.log`.

use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::daemon::Started;
use crate::deployment::{DEFAULT_IP, Deployment, IP_ENV};
use crate::service::Service;
use crate::{Store, loopback};

const SHELL: &str = "/bin/sh";
const KILL: &str = "/bin/kill";

/// How long a just-started service is watched for an immediate exit, such
/// as a command that doesn't exist.
const START_CHECK: Duration = Duration::from_millis(500);
/// How long a service gets to shut down before it is killed.
const STOP_WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// Fail unless the deployment's address exists on this machine. Every
/// address but localhost has to be assigned by `stagehand setup`.
pub fn check_address(deployment: &Deployment) -> Result<()> {
    if deployment.ip != DEFAULT_IP && !loopback::assigned()?.contains(&deployment.ip) {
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

/// `command` set up to run for `deployment` in `checkout`.
fn shell(command: &str, deployment: &Deployment, checkout: &Path) -> Command {
    let mut shell = Command::new(SHELL);
    shell
        .arg("-c")
        .arg(command)
        .current_dir(checkout)
        .env(IP_ENV, deployment.ip.to_string());
    shell
}

/// Run `command` and wait for it, with its output going to the terminal.
fn run(
    what: &str,
    command: &str,
    deployment: &Deployment,
    service: &Service,
    checkout: &Path,
) -> Result<()> {
    let status = shell(command, deployment, checkout)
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
pub fn deps_start(deployment: &Deployment, service: &Service, checkout: &Path) -> Result<bool> {
    match &service.deps_start {
        Some(command) => run("deps start", command, deployment, service, checkout).map(|()| true),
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
    let dir = log_path.parent().expect("log files are in a directory");
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let log = File::options()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;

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
) -> Result<bool> {
    let pid = running(store, &deployment.name, &service.name);
    let mut stopped = pid.is_some();
    if let Some(command) = &service.stop {
        run("stop", command, deployment, service, checkout)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::DEFAULT_NAME;
    use crate::service::ServiceUpdate;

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
                start: Some(format!("echo \"$PWD ${IP_ENV}\"; sleep 30")),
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
        assert_eq!(log.trim(), format!("{repo} 127.0.0.1"));

        assert!(stop(&fx.store, &fx.deployment, &service, &service.repo)?);
        assert_eq!(running(&fx.store, DEFAULT_NAME, "api"), None);
        assert!(!stop(&fx.store, &fx.deployment, &service, &service.repo)?);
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
                deps_start: Some(format!("echo \"${IP_ENV}\" > deps-started")),
                stop: Some("touch stop-ran".into()),
                ..Default::default()
            },
        )?;

        assert!(!deps_start(&fx.deployment, &plain, &plain.repo)?);
        assert!(deps_start(&fx.deployment, &full, &full.repo)?);
        let marker = std::fs::read_to_string(full.repo.join("deps-started"))?;
        assert_eq!(marker.trim(), "127.0.0.1");

        start(&fx.store, &fx.deployment, &full, &full.repo)?;
        assert!(stop(&fx.store, &fx.deployment, &full, &full.repo)?);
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
        assert!(deps_start(&fx.deployment, &service, &service.repo).is_err());
        Ok(())
    }

    #[test]
    fn the_default_address_needs_no_setup() -> Result<()> {
        let fx = Fixture::new()?;
        check_address(&fx.deployment)
    }
}
