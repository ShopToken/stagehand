//! stagehand's loopback addresses: `127.42.0.1` to `127.42.0.10`, assigned to
//! `lo0` as aliases. macOS only.
//!
//! Each address hosts one set of services on fixed ports, so several sets can
//! run side by side on the same ports. macOS only answers on `127.0.0.1` out
//! of the box, so the others have to be added to `lo0` first. Aliases are not
//! persisted: they disappear on reboot and setup has to be run again.

use std::net::Ipv4Addr;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Base of stagehand's loopback block. The reserved addresses count up from
/// the one after this. Also the default for the `ip.start` config value.
pub const START: Ipv4Addr = Ipv4Addr::new(127, 42, 0, 0);

/// How many addresses stagehand reserves.
pub const ADDRESS_COUNT: u8 = 10;

const INTERFACE: &str = "lo0";
// Absolute paths, so a modified PATH can't change what runs as root.
const IFCONFIG: &str = "/sbin/ifconfig";
const SUDO: &str = "/usr/bin/sudo";

/// Whether an address had to be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Changed,
    /// The address was already in the requested state; nothing was run.
    Unchanged,
}

/// The addresses stagehand reserves, in order: `127.42.0.1` to `127.42.0.10`.
pub fn addresses() -> Vec<Ipv4Addr> {
    (1..=ADDRESS_COUNT)
        .map(|n| Ipv4Addr::from(u32::from(START) + u32::from(n)))
        .collect()
}

/// All IPv4 addresses currently assigned to `lo0`, including `127.0.0.1`.
pub fn assigned() -> Result<Vec<Ipv4Addr>> {
    require_macos()?;
    let output = Command::new(IFCONFIG)
        .arg(INTERFACE)
        .output()
        .with_context(|| format!("running {IFCONFIG} {INTERFACE}"))?;
    if !output.status.success() {
        bail!(
            "{IFCONFIG} {INTERFACE} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(parse_ifconfig(&String::from_utf8_lossy(&output.stdout)))
}

/// Assign every stagehand address that is missing from `lo0`. Needs root: when
/// not already running as root, sudo asks for a password.
pub fn setup() -> Result<Vec<(Ipv4Addr, Outcome)>> {
    apply("alias", |present| !present)
}

/// Remove every stagehand address from `lo0`. Needs root, as [`setup`] does.
pub fn teardown() -> Result<Vec<(Ipv4Addr, Outcome)>> {
    apply("-alias", |present| present)
}

/// Run `ifconfig lo0 <action> <addr>` for each stagehand address where
/// `needs_change(currently_assigned)` says so.
fn apply(action: &str, needs_change: fn(bool) -> bool) -> Result<Vec<(Ipv4Addr, Outcome)>> {
    let current = assigned()?;
    let mut results = Vec::new();
    for addr in addresses() {
        let outcome = if needs_change(current.contains(&addr)) {
            run_privileged(&ifconfig_args(addr, action))?;
            Outcome::Changed
        } else {
            Outcome::Unchanged
        };
        results.push((addr, outcome));
    }
    Ok(results)
}

fn require_macos() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("stagehand's loopback addresses are only supported on macOS");
    }
    Ok(())
}

fn ifconfig_args(addr: Ipv4Addr, action: &str) -> Vec<String> {
    vec![INTERFACE.to_string(), action.to_string(), addr.to_string()]
}

/// Run `ifconfig` as root via sudo, with the terminal attached so sudo can
/// ask for a password. Under `sudo stagehand ...` this runs without a prompt.
fn run_privileged(args: &[String]) -> Result<()> {
    let status = Command::new(SUDO)
        .arg(IFCONFIG)
        .args(args)
        .status()
        .with_context(|| format!("running {SUDO} {IFCONFIG}"))?;
    if !status.success() {
        bail!("`sudo {IFCONFIG} {}` failed ({status})", args.join(" "));
    }
    Ok(())
}

/// Pull the IPv4 addresses out of `ifconfig lo0` output, whose address lines
/// look like `\tinet 127.0.0.1 netmask 0xff000000`.
fn parse_ifconfig(output: &str) -> Vec<Ipv4Addr> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            match words.next() {
                Some("inet") => words.next()?.parse().ok(),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inet_lines_and_ignores_the_rest() {
        let output = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\toptions=1203<RXCSUM,TXCSUM,TXSTATUS,SW_TIMESTAMP>
\tinet 127.0.0.1 netmask 0xff000000
\tinet6 ::1 prefixlen 128
\tinet6 fe80::1%lo0 prefixlen 64 scopeid 0x1
\tinet 127.42.0.1 netmask 0xff000000
\tnd6 options=201<PERFORMNUD,DAD>
";
        assert_eq!(
            parse_ifconfig(output),
            [Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 42, 0, 1)]
        );
    }

    #[test]
    fn reserves_ten_loopback_addresses_and_never_localhost() {
        let addrs = addresses();
        assert_eq!(addrs.len(), 10);
        assert_eq!(addrs[0], Ipv4Addr::new(127, 42, 0, 1));
        assert_eq!(addrs[9], Ipv4Addr::new(127, 42, 0, 10));
        assert!(addrs.iter().all(|a| a.is_loopback()));
        assert!(!addrs.contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn builds_the_expected_ifconfig_arguments() {
        let addr = Ipv4Addr::new(127, 42, 0, 1);
        assert_eq!(ifconfig_args(addr, "alias"), ["lo0", "alias", "127.42.0.1"]);
        assert_eq!(
            ifconfig_args(addr, "-alias"),
            ["lo0", "-alias", "127.42.0.1"]
        );
    }
}
