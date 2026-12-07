//! Command-line interface: argument definitions and the non-interactive
//! command handlers.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use stagehand::daemon::Started;
use stagehand::deployment::{self, DeploymentUpdate, Status};
use stagehand::loopback::{self, Outcome};
use stagehand::runner::Output;
use stagehand::service::{self, ServiceUpdate};
use stagehand::{Saved, Store, config, dns, proxy, runner, worktree};

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    /// Path to the SQLite database file [default: ~/.stagehand/stagehand.db]
    #[arg(long, env = "STAGEHAND_DB", global = true)]
    pub db: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Open the interactive terminal UI
    Tui,
    /// Assign stagehand's loopback addresses (127.42.0.1-10) to lo0 and point
    /// the service domain at stagehand's name server. macOS only; asks for
    /// your password, and the addresses have to be set up again after a
    /// reboot
    Setup {
        /// Undo the setup instead
        #[arg(long)]
        remove: bool,
    },
    /// Read and change configuration values
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage the services stagehand runs
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Manage deployments: sets of the services on their own address
    Deployment {
        #[command(subcommand)]
        command: DeploymentCommand,
    },
    /// Run the reverse proxy that serves every published service as
    /// http://<service>.<deployment>.<domain>:<proxy.port>
    Proxy {
        #[command(subcommand)]
        command: ProxyCommand,
    },
}

#[derive(Subcommand)]
pub enum ProxyCommand {
    /// Start the proxy and its name server in the background
    Start,
    /// Stop the proxy and its name server
    Stop,
    /// Show whether the proxy is running, and the address of every
    /// published service
    Status,
}

#[derive(Subcommand)]
pub enum DeploymentCommand {
    /// Print one deployment's address and status, then each service's
    /// branch and URL. The status is `degraded` when the deployment is up
    /// but some services aren't running, and `partial` when it is down but
    /// some still are
    Get { name: String },
    /// Create a deployment, or change the given settings of an existing one
    Set {
        name: String,
        /// Loopback address to use, from 127.42.0.2-10 [default for a new
        /// deployment: the first free one]. 127.0.0.1 is accepted but not
        /// recommended
        #[arg(long)]
        ip: Option<Ipv4Addr>,
        /// Deploy SERVICE from BRANCH; repeat for several services. An empty
        /// BRANCH goes back to the default, main. A running service is
        /// restarted in the checkout of its new branch
        #[arg(long, value_name = "SERVICE=BRANCH", value_parser = parse_service_branch)]
        branch: Vec<(String, String)>,
    },
    /// List every deployment, with its address and status
    List,
    /// Delete a deployment, freeing its name and address
    Delete { name: String },
    /// Start a deployment: the proxy, then each service's dependencies,
    /// then every service, with the deployment's address in BASE_SERVICE_IP
    /// and its name in DEPLOYMENT_NAME.
    /// Each service runs in the checkout of its repo that has the
    /// deployment's branch; a worktree is created if there is none
    Up {
        name: String,
        /// Start only these services [default: every service]
        #[arg(value_name = "SERVICE")]
        services: Vec<String>,
    },
    /// Stop a deployment's services, leaving their dependencies running
    Down {
        name: String,
        /// Stop only these services [default: every service]
        #[arg(value_name = "SERVICE")]
        services: Vec<String>,
    },
}

fn parse_service_branch(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((service, branch)) if !service.is_empty() => {
            Ok((service.to_string(), branch.to_string()))
        }
        _ => Err("expected SERVICE=BRANCH".to_string()),
    }
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Print one service's settings
    Get { name: String },
    /// Create a service, or change the given settings of an existing one
    Set {
        name: String,
        /// Path to the root of the service's git repository (required for a new service)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Command that starts the service's dependencies; "" clears it
        #[arg(long, allow_hyphen_values = true)]
        deps_start: Option<String>,
        /// Command that starts the service (required for a new service)
        #[arg(long, allow_hyphen_values = true)]
        start: Option<String>,
        /// Command that stops the service; "" clears it
        #[arg(long, allow_hyphen_values = true)]
        stop: Option<String>,
        /// Command that stops the service's dependencies; "" clears it
        #[arg(long, allow_hyphen_values = true)]
        deps_stop: Option<String>,
        /// Port a reverse proxy exposes the service on; "" clears it
        #[arg(long, value_name = "PORT")]
        publish_port: Option<String>,
    },
    /// List every service
    List,
    /// Delete a service
    Delete { name: String },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Print the value for a name (the default if nothing is stored)
    Get { name: String },
    /// Store a value for a name, replacing any existing one
    Set { name: String, value: String },
    /// List every value, stored or default
    List,
    /// Delete the stored value for a name, reverting to its default if it has one
    Delete { name: String },
}

/// `domain` is the service domain to point at stagehand's name server.
pub fn setup(domain: &str, remove: bool) -> Result<()> {
    let (results, changed, unchanged) = if remove {
        (loopback::teardown()?, "removed", "not assigned")
    } else {
        (loopback::setup()?, "added", "already assigned")
    };
    for (addr, outcome) in results {
        let status = match outcome {
            Outcome::Changed => changed,
            Outcome::Unchanged => unchanged,
        };
        println!("{addr}\t{status}");
    }

    let resolver = dns::resolver_path(domain);
    let (outcome, changed, unchanged) = if remove {
        (dns::remove_resolver(domain)?, "removed", "not installed")
    } else {
        (
            dns::install_resolver(domain)?,
            "installed",
            "already installed",
        )
    };
    let status = match outcome {
        Outcome::Changed => changed,
        Outcome::Unchanged => unchanged,
    };
    println!("{}\t{status}", resolver.display());
    Ok(())
}

/// The domain `setup` works on when it can't read the configured one.
pub fn default_domain() -> &'static str {
    config::default_value("dns.domain").expect("dns.domain has a default")
}

pub fn proxy(store: &Store, command: ProxyCommand) -> Result<()> {
    match command {
        ProxyCommand::Start => ensure_proxy(store)?,
        ProxyCommand::Stop => {
            let stopped = |was_running| {
                if was_running {
                    "stopped"
                } else {
                    "not running"
                }
            };
            println!("proxy\t{}", stopped(proxy::stop(store)?));
            println!("dns\t{}", stopped(dns::stop(store)?));
        }
        ProxyCommand::Status => {
            let port = proxy::port(store)?;
            let domain = dns::domain(store)?;
            match proxy::running(store) {
                Some(pid) => println!("proxy\trunning on {}:{port} (pid {pid})", proxy::LISTEN),
                None => println!("proxy\tstopped"),
            }
            match dns::running(store) {
                Some(pid) => println!("dns\trunning on {}:{} (pid {pid})", dns::ADDRESS, dns::PORT),
                None => println!("dns\tstopped"),
            }
            resolver_hint(&domain);
            for route in proxy::routes(store)? {
                println!("{}\t{}", route.url(port), route.upstream);
            }
        }
    }
    Ok(())
}

/// Say so when macOS isn't yet resolving `domain` through stagehand.
fn resolver_hint(domain: &str) {
    if !dns::resolver_ready(domain) {
        println!(
            "resolver\t{} is not installed, so names under {domain} won't resolve: \
             run `stagehand setup`",
            dns::resolver_path(domain).display()
        );
    }
}

pub fn config(store: &Store, command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Get { name } => match store.config_get(&name)? {
            Some(value) => println!("{value}"),
            None => bail!("no config value named `{name}`"),
        },
        ConfigCommand::Set { name, value } => {
            store.config_set(&name, &value)?;
            println!("set {name}");
        }
        ConfigCommand::List => {
            for entry in store.config_list()? {
                let tag = if entry.is_default { "\t(default)" } else { "" };
                println!("{}\t{}{tag}", entry.name, entry.value);
            }
        }
        ConfigCommand::Delete { name } => {
            let deleted = store.config_delete(&name)?;
            match (deleted, store.config_get(&name)?) {
                (true, Some(default)) => println!("deleted {name}; now the default: {default}"),
                (true, None) => println!("deleted {name}"),
                (false, Some(_)) => println!("{name} is already at its default"),
                (false, None) => bail!("no config value named `{name}`"),
            }
        }
    }
    Ok(())
}

pub fn service(store: &Store, command: ServiceCommand) -> Result<()> {
    match command {
        ServiceCommand::Get { name } => {
            let Some(service) = store.service_get(&name)? else {
                bail!("no service named `{name}`");
            };
            let optional = |command: Option<String>| command.unwrap_or_else(|| "-".to_string());
            println!("name\t{}", service.name);
            println!("repo\t{}", service.repo.display());
            println!("deps-start\t{}", optional(service.deps_start));
            println!("start\t{}", service.start);
            println!("stop\t{}", optional(service.stop));
            println!("deps-stop\t{}", optional(service.deps_stop));
            println!(
                "publish-port\t{}",
                optional(service.publish_port.map(|port| port.to_string()))
            );
        }
        ServiceCommand::Set {
            name,
            repo,
            deps_start,
            start,
            stop,
            deps_stop,
            publish_port,
        } => {
            let update = ServiceUpdate {
                repo,
                deps_start,
                start,
                stop,
                deps_stop,
                publish_port: publish_port
                    .as_deref()
                    .map(service::parse_publish_port)
                    .transpose()?,
            };
            match store.service_set(&name, &update)? {
                Saved::Created => println!("created {name}"),
                Saved::Updated => println!("updated {name}"),
            }
        }
        ServiceCommand::List => {
            // The same fields, in the same order, as `get`.
            let optional = |value: Option<String>| value.unwrap_or_else(|| "-".to_string());
            for service in store.service_list()? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    service.name,
                    service.repo.display(),
                    optional(service.deps_start),
                    service.start,
                    optional(service.stop),
                    optional(service.deps_stop),
                    optional(service.publish_port.map(|port| port.to_string())),
                );
            }
        }
        ServiceCommand::Delete { name } => {
            if !store.service_delete(&name)? {
                bail!("no service named `{name}`");
            }
            println!("deleted {name}");
        }
    }
    Ok(())
}

/// Start the proxy and name server unless they are running, and say so.
fn ensure_proxy(store: &Store) -> Result<()> {
    let port = proxy::port(store)?;
    match proxy::start(store)? {
        Started::Started => println!("proxy\tstarted on {}:{port}", proxy::LISTEN),
        Started::AlreadyRunning => println!("proxy\talready running"),
    }
    match dns::start(store)? {
        Started::Started => println!("dns\tstarted on {}:{}", dns::ADDRESS, dns::PORT),
        Started::AlreadyRunning => println!("dns\talready running"),
    }
    resolver_hint(&dns::domain(store)?);
    Ok(())
}

/// The services called `names`, or every service when none is named.
fn chosen_services(store: &Store, names: &[String]) -> Result<Vec<service::Service>> {
    let mut services = store.service_list()?;
    if names.is_empty() {
        return Ok(services);
    }
    for name in names {
        if !services.iter().any(|service| &service.name == name) {
            bail!("no service named `{name}`");
        }
    }
    services.retain(|service| names.contains(&service.name));
    Ok(services)
}

/// Bring up `only` these services of the deployment, or all of them when
/// none is named.
fn deployment_up(store: &Store, name: &str, only: &[String]) -> Result<()> {
    let Some(deployment) = store.deployment_get(name)? else {
        bail!("no deployment named `{name}`");
    };
    let chosen = chosen_services(store, only)?;
    runner::check_address(&deployment)?;

    // Each service runs in the checkout that has the deployment's branch
    // for it. All of them are found, or made, before anything is started.
    let mut services = Vec::new();
    for service in chosen {
        let branch = deployment.branch(&service.name);
        let (checkout, origin) = worktree::ensure(store, &service, branch).with_context(|| {
            format!(
                "deployment `{name}` runs service `{0}` from branch `{branch}`; to use another, \
                 run `stagehand deployment set {name} --branch {0}=<branch>`",
                service.name
            )
        })?;
        let made = match origin {
            worktree::Origin::Created => "\t(new worktree)",
            worktree::Origin::Existing => "",
        };
        println!(
            "checkout\t{}\t{branch}\t{}{made}",
            service.name,
            checkout.display()
        );
        services.push((service, checkout));
    }
    ensure_proxy(store)?;

    for (service, checkout) in &services {
        if service.deps_start.is_some() {
            println!("deps\t{}\tstarting", service.name);
            runner::deps_start(store, &deployment, service, checkout, Output::Terminal)?;
            println!("deps\t{}\tready", service.name);
        }
    }

    // Recorded before the first service starts, so a partly started
    // deployment can still be brought down. Starting only some services
    // doesn't bring the deployment up, unless they were the last ones down.
    if only.is_empty() {
        store.deployment_set_status(name, Status::Running)?;
    }
    let mut failures = 0;
    for (service, checkout) in &services {
        let log = runner::log_path(store, name, &service.name);
        match runner::start(store, &deployment, service, checkout) {
            Ok(Started::Started) => {
                println!("service\t{}\tstarted\t{}", service.name, log.display())
            }
            Ok(Started::AlreadyRunning) => println!("service\t{}\talready running", service.name),
            Err(err) => {
                failures += 1;
                println!("service\t{}\tfailed: {err:#}", service.name);
            }
        }
    }

    if !only.is_empty() {
        runner::settle_status(store, name)?;
    }

    let port = proxy::port(store)?;
    for route in proxy::routes(store)? {
        let started = services
            .iter()
            .any(|(service, _)| service.name == route.service);
        if route.deployment == name && started {
            println!("{}\t{}", route.url(port), route.upstream);
        }
    }
    if failures > 0 {
        bail!("{failures} of {} services did not start", services.len());
    }
    Ok(())
}

/// Bring down `only` these services of the deployment, or all of them when
/// none is named.
fn deployment_down(store: &Store, name: &str, only: &[String]) -> Result<()> {
    let Some(deployment) = store.deployment_get(name)? else {
        bail!("no deployment named `{name}`");
    };
    let mut failures = 0;
    for service in chosen_services(store, only)? {
        // A stop command runs where the service was started: the checkout
        // with its branch. Nothing is created to stop a service.
        let branch = deployment.branch(&service.name);
        let checkout = worktree::find(&service.repo, branch)
            .ok()
            .flatten()
            .unwrap_or_else(|| service.repo.clone());
        match runner::stop(store, &deployment, &service, &checkout, Output::Terminal) {
            Ok(true) => println!("service\t{}\tstopped", service.name),
            Ok(false) => println!("service\t{}\tnot running", service.name),
            Err(err) => {
                failures += 1;
                println!("service\t{}\tfailed: {err:#}", service.name);
            }
        }
    }
    if !only.is_empty() {
        // Stopping only some services doesn't bring the deployment down,
        // unless they were the last ones running.
        runner::settle_status(store, name)?;
    }
    if failures > 0 {
        bail!("{failures} services could not be stopped");
    }
    if only.is_empty() {
        store.deployment_set_status(name, Status::Stopped)?;
    }
    Ok(())
}

pub fn deployment(store: &Store, command: DeploymentCommand) -> Result<()> {
    match command {
        DeploymentCommand::Get { name } => {
            let Some(deployment) = store.deployment_get(&name)? else {
                bail!("no deployment named `{name}`");
            };
            println!("name\t{}", deployment.name);
            println!("ip\t{}", deployment.ip);
            let services = store.service_list()?;
            let health = runner::health(store, &deployment, &services);
            println!("status\t{health}");
            // Every service has a branch, recorded or not; only the ones
            // with a publish port have a URL.
            let port = proxy::port(store)?;
            let routes = proxy::routes(store)?;
            for service in services {
                let branch = deployment.branch(&service.name);
                let url = routes
                    .iter()
                    .find(|route| route.deployment == name && route.service == service.name)
                    .map(|route| format!("\t{}", route.url(port)))
                    .unwrap_or_default();
                println!("{}\t{branch}{url}", service.name);
            }
        }
        DeploymentCommand::Set { name, ip, branch } => {
            let update = DeploymentUpdate {
                ip,
                branches: branch,
            };
            let (saved, restarted) =
                runner::deployment_set(store, &name, &update, Output::Terminal)?;
            if let Some(warning) = update.ip.and_then(deployment::address_warning) {
                eprintln!("warning: {warning}");
            }
            let ip = store.deployment_get(&name)?.map(|deployment| deployment.ip);
            match (saved, ip) {
                (Saved::Created, Some(ip)) => println!("created {name} on {ip}"),
                (Saved::Created, None) => println!("created {name}"),
                (Saved::Updated, _) => println!("updated {name}"),
            }
            for restart in restarted {
                println!(
                    "service\t{}\trestarted\t{}\t{}",
                    restart.service,
                    restart.branch,
                    restart.checkout.display()
                );
            }
        }
        DeploymentCommand::List => {
            let services = store.service_list()?;
            for deployment in store.deployment_list()? {
                let health = runner::health(store, &deployment, &services);
                println!("{}\t{}\t{health}", deployment.name, deployment.ip);
            }
        }
        DeploymentCommand::Delete { name } => {
            if !store.deployment_delete(&name)? {
                bail!("no deployment named `{name}`");
            }
            println!("deleted {name}");
        }
        DeploymentCommand::Up { name, services } => deployment_up(store, &name, &services)?,
        DeploymentCommand::Down { name, services } => deployment_down(store, &name, &services)?,
    }
    Ok(())
}
