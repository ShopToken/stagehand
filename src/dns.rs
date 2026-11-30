//! Local name resolution for published services: a dnsmasq that answers
//! every name under the configured domain (`dns.domain`, by default
//! `ltv.internal`) with `127.0.0.1`, where the reverse proxy listens.
//!
//! macOS only sends it queries for that domain, through the file
//! `/etc/resolver/<domain>` that `stagehand setup` installs. Lookups of other
//! names never touch it, and while it isn't running names under the domain
//! simply fail to resolve.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::daemon::{Daemon, Started, path_text};
use crate::loopback::Outcome;
use crate::{Store, validate_label};

/// Where dnsmasq listens. Not 53, so it needs no root and can't clash with
/// another resolver.
pub const PORT: u16 = 5354;
/// The address dnsmasq listens on, and the one every name resolves to.
pub const ADDRESS: Ipv4Addr = Ipv4Addr::LOCALHOST;

const CONFIG_FILE: &str = "dnsmasq.conf";
const RESOLVER_DIR: &str = "/etc/resolver";
// Absolute paths, so a modified PATH can't change what runs as root.
const SUDO: &str = "/usr/bin/sudo";
const MKDIR: &str = "/bin/mkdir";
const INSTALL: &str = "/usr/bin/install";
const RM: &str = "/bin/rm";

/// A domain is dot-separated labels, such as `ltv.internal`.
pub fn validate_domain(domain: &str) -> Result<()> {
    for label in domain.split('.') {
        validate_label("domain", label)
            .with_context(|| format!("`{domain}` is not a usable domain"))?;
    }
    Ok(())
}

/// The configured domain that published names live under.
pub fn domain(store: &Store) -> Result<String> {
    let domain = store
        .config_get("dns.domain")?
        .context("no dns.domain configured")?;
    validate_domain(&domain).context("config value dns.domain")?;
    Ok(domain)
}

fn daemon(store: &Store) -> Daemon {
    Daemon {
        program: "dnsmasq",
        dir: store.dir().join("dnsmasq"),
    }
}

/// The dnsmasq config: answer everything under `domain`, forward nothing.
fn render(domain: &str, dir: &Path) -> Result<String> {
    let dir = path_text(dir)?;
    Ok(format!(
        "# Written by stagehand; changes are overwritten.\n\
         port={PORT}\n\
         listen-address={ADDRESS}\n\
         bind-interfaces\n\
         no-resolv\n\
         no-hosts\n\
         address=/{domain}/{ADDRESS}\n\
         pid-file={dir}/dnsmasq.pid\n\
         log-facility={dir}/dnsmasq.log\n"
    ))
}

/// The process id of the running dnsmasq, if any.
pub fn running(store: &Store) -> Option<u32> {
    daemon(store).pid()
}

/// Start dnsmasq in the background, or bring a running one up to date.
pub fn start(store: &Store) -> Result<Started> {
    let daemon = daemon(store);
    if daemon.pid().is_some() {
        sync(store)?;
        return Ok(Started::AlreadyRunning);
    }
    daemon.write(CONFIG_FILE, &render(&domain(store)?, &daemon.dir)?)?;
    launch(&daemon)?;
    Ok(Started::Started)
}

fn launch(daemon: &Daemon) -> Result<()> {
    let config = daemon.dir.join(CONFIG_FILE);
    daemon.run(&[&format!("--conf-file={}", path_text(&config)?)])?;
    daemon.wait_until_running()?;
    Ok(())
}

/// Stop dnsmasq. Returns whether it was running.
pub fn stop(store: &Store) -> Result<bool> {
    daemon(store).stop()
}

/// If dnsmasq is running with an out-of-date config (the domain changed),
/// restart it with the current one.
pub fn sync(store: &Store) -> Result<()> {
    let daemon = daemon(store);
    if daemon.pid().is_none() {
        return Ok(());
    }
    if daemon.write(CONFIG_FILE, &render(&domain(store)?, &daemon.dir)?)? {
        daemon.stop()?;
        launch(&daemon)?;
    }
    Ok(())
}

/// The file that tells macOS to resolve `domain` through stagehand's dnsmasq.
pub fn resolver_path(domain: &str) -> PathBuf {
    Path::new(RESOLVER_DIR).join(domain)
}

fn resolver_contents() -> String {
    format!("# Written by stagehand setup.\nnameserver {ADDRESS}\nport {PORT}\n")
}

/// Whether macOS is set up to resolve `domain` through stagehand's dnsmasq.
pub fn resolver_ready(domain: &str) -> bool {
    std::fs::read_to_string(resolver_path(domain))
        .is_ok_and(|current| current == resolver_contents())
}

/// Install the resolver file for `domain`. Needs root: when not already
/// running as root, sudo asks for a password.
pub fn install_resolver(domain: &str) -> Result<Outcome> {
    require_macos()?;
    validate_domain(domain)?;
    if resolver_ready(domain) {
        return Ok(Outcome::Unchanged);
    }
    let staged = std::env::temp_dir().join(format!("stagehand-resolver-{}", std::process::id()));
    std::fs::write(&staged, resolver_contents())
        .with_context(|| format!("writing {}", staged.display()))?;
    let target = resolver_path(domain);
    let installed = sudo(MKDIR, &["-p", RESOLVER_DIR]).and_then(|()| {
        sudo(
            INSTALL,
            &["-m", "644", path_text(&staged)?, path_text(&target)?],
        )
    });
    let _ = std::fs::remove_file(&staged);
    installed?;
    Ok(Outcome::Changed)
}

/// Remove the resolver file for `domain`. Needs root, as
/// [`install_resolver`] does.
pub fn remove_resolver(domain: &str) -> Result<Outcome> {
    require_macos()?;
    validate_domain(domain)?;
    let target = resolver_path(domain);
    if !target.exists() {
        return Ok(Outcome::Unchanged);
    }
    sudo(RM, &["-f", path_text(&target)?])?;
    Ok(Outcome::Changed)
}

fn require_macos() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("stagehand's name resolution is only supported on macOS");
    }
    Ok(())
}

/// Run `program` as root via sudo, with the terminal attached so sudo can
/// ask for a password.
fn sudo(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(SUDO)
        .arg(program)
        .args(args)
        .status()
        .with_context(|| format!("running {SUDO} {program}"))?;
    if !status.success() {
        bail!("`sudo {program} {}` failed ({status})", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_answers_the_whole_domain_locally() -> Result<()> {
        let conf = render("ltv.internal", Path::new("/state/dnsmasq"))?;
        assert!(conf.contains("address=/ltv.internal/127.0.0.1\n"));
        assert!(conf.contains("port=5354\n"));
        assert!(conf.contains("listen-address=127.0.0.1\n"));
        assert!(conf.contains("pid-file=/state/dnsmasq/dnsmasq.pid\n"));
        Ok(())
    }

    #[test]
    fn the_resolver_file_points_the_domain_at_dnsmasq() {
        assert_eq!(
            resolver_path("ltv.internal"),
            Path::new("/etc/resolver/ltv.internal")
        );
        assert!(resolver_contents().contains("nameserver 127.0.0.1\nport 5354\n"));
    }

    #[test]
    fn domains_are_dot_separated_labels() {
        assert!(validate_domain("ltv.internal").is_ok());
        assert!(validate_domain("internal").is_ok());
        for bad in [
            "",
            "ltv..internal",
            ".internal",
            "ltv/internal",
            "ltv internal",
        ] {
            assert!(validate_domain(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_domain_comes_from_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("stagehand.db"))?;
        assert_eq!(domain(&store)?, "ltv.internal");
        store.config_set("dns.domain", "dev.test")?;
        assert_eq!(domain(&store)?, "dev.test");
        store.config_set("dns.domain", "not a domain; }")?;
        assert!(domain(&store).is_err());
        Ok(())
    }
}
