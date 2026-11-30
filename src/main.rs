use anyhow::Result;
use clap::Parser;
use stagehand::{Store, dns, proxy};

mod cli;
mod tui;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let args = Cli::parse();
    // Opened on demand: not every command needs the database.
    let open_store = || -> Result<Store> {
        let db = match &args.db {
            Some(path) => path.clone(),
            None => Store::default_path()?,
        };
        Store::open(&db)
    };

    // After a change, bring a running proxy up to date with it.
    let changed = |store: Store, result: Result<()>| result.and_then(|()| proxy::sync(&store));

    match args.command {
        Command::Tui => tui::run(&open_store()?),
        Command::Setup { remove } => {
            // As root (`sudo stagehand setup`) the database is left alone, so
            // it doesn't end up with files only root can write.
            let domain = if running_as_root() {
                let domain = cli::default_domain();
                eprintln!(
                    "running as root: using the default domain {domain}, not a configured \
                     dns.domain"
                );
                domain.to_string()
            } else {
                dns::domain(&open_store()?)?
            };
            cli::setup(&domain, remove)
        }
        Command::Config { command } => {
            let store = open_store()?;
            let result = cli::config(&store, command);
            changed(store, result)
        }
        Command::Service { command } => {
            let store = open_store()?;
            let result = cli::service(&store, command);
            changed(store, result)
        }
        Command::Deployment { command } => {
            let store = open_store()?;
            let result = cli::deployment(&store, command);
            changed(store, result)
        }
        Command::Proxy { command } => cli::proxy(&open_store()?, command),
    }
}

fn running_as_root() -> bool {
    std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
}
