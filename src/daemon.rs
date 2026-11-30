//! Background processes stagehand starts and stops (nginx, dnsmasq). Each one
//! keeps its config, pid file and logs in its own directory next to the
//! database.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const KILL: &str = "/bin/kill";
const PS: &str = "/bin/ps";

/// How long to wait for a process to appear after starting it, or to go
/// away after stopping it.
const WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

/// What a start request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    Started,
    AlreadyRunning,
}

pub(crate) struct Daemon {
    /// Program name: looked up on `PATH`, and names the pid file.
    pub program: &'static str,
    pub dir: PathBuf,
}

impl Daemon {
    pub fn pid_file(&self) -> PathBuf {
        self.dir.join(format!("{}.pid", self.program))
    }

    /// The process id, if the daemon is running. A pid file left behind by
    /// a process that has gone (or whose id now belongs to something else)
    /// doesn't count.
    pub fn pid(&self) -> Option<u32> {
        let text = std::fs::read_to_string(self.pid_file()).ok()?;
        let pid: u32 = text.trim().parse().ok()?;
        let output = Command::new(PS)
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .ok()?;
        let command = String::from_utf8_lossy(&output.stdout);
        (output.status.success() && command.contains(self.program)).then_some(pid)
    }

    /// Write `contents` to `file` in the daemon's directory. Returns whether
    /// that changed what was there.
    pub fn write(&self, file: &str, contents: &str) -> Result<bool> {
        let path = self.dir.join(file);
        if std::fs::read_to_string(&path).is_ok_and(|current| current == contents) {
            return Ok(false);
        }
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating directory {}", self.dir.display()))?;
        std::fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// Run the daemon's program with `args` and wait for it to return, which
    /// for a start is once it has gone into the background.
    pub fn run(&self, args: &[&str]) -> Result<()> {
        let program = self.program;
        let output = Command::new(program).args(args).output().map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                anyhow::anyhow!(
                    "`{program}` was not found on PATH; the stagehand Nix package provides it, \
                     as does `nix develop` in the stagehand repository"
                )
            } else {
                anyhow::Error::new(err).context(format!("running {program}"))
            }
        })?;
        if !output.status.success() {
            bail!(
                "{program} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Wait for a just-started daemon to write its pid file.
    pub fn wait_until_running(&self) -> Result<u32> {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(pid) = self.pid() {
                return Ok(pid);
            }
            if Instant::now() > deadline {
                bail!(
                    "{} did not start; see the logs in {}",
                    self.program,
                    self.dir.display()
                );
            }
            sleep(POLL);
        }
    }

    /// Send `signal` (such as `HUP`) to the daemon. Returns whether it was
    /// running.
    pub fn signal(&self, signal: &str) -> Result<bool> {
        let Some(pid) = self.pid() else {
            return Ok(false);
        };
        let status = Command::new(KILL)
            .args([&format!("-{signal}"), &pid.to_string()])
            .status()
            .with_context(|| format!("running {KILL}"))?;
        if !status.success() {
            bail!("could not signal {} (pid {pid})", self.program);
        }
        Ok(true)
    }

    /// Stop the daemon and wait for it to exit. Returns whether it was
    /// running.
    pub fn stop(&self) -> Result<bool> {
        if !self.signal("TERM")? {
            return Ok(false);
        }
        let deadline = Instant::now() + WAIT;
        while self.pid().is_some() {
            if Instant::now() > deadline {
                bail!("{} did not stop", self.program);
            }
            sleep(POLL);
        }
        Ok(true)
    }
}

/// A path as text for a config file or command line.
pub(crate) fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is not valid UTF-8", path.display()))
}
