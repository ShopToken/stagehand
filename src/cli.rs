//! Command-line interface: argument definitions and the non-interactive
//! command handlers.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use maestro::Store;
use maestro::loopback::{self, Outcome};
use maestro::service::{Saved, ServiceUpdate};

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    /// Path to the SQLite database file [default: ~/.maestro/maestro.db]
    #[arg(long, env = "MAESTRO_DB", global = true)]
    pub db: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Open the interactive terminal UI
    Tui,
    /// Assign maestro's loopback addresses (127.42.0.1-10) to lo0. macOS
    /// only; needs root, and has to be re-run after a reboot
    Setup {
        /// Remove the addresses instead of assigning them
        #[arg(long)]
        remove: bool,
    },
    /// Read and change configuration values
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage the services maestro runs
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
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

pub fn setup(remove: bool) -> Result<()> {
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
    Ok(())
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
        }
        ServiceCommand::Set {
            name,
            repo,
            deps_start,
            start,
            stop,
            deps_stop,
        } => {
            let update = ServiceUpdate {
                repo,
                deps_start,
                start,
                stop,
                deps_stop,
            };
            match store.service_set(&name, &update)? {
                Saved::Created => println!("created {name}"),
                Saved::Updated => println!("updated {name}"),
            }
        }
        ServiceCommand::List => {
            for service in store.service_list()? {
                println!("{}\t{}", service.name, service.repo.display());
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
