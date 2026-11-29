//! Command-line interface: argument definitions and the non-interactive
//! command handlers.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use maestro::Store;
use maestro::loopback::{self, Outcome};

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
    /// Add a note
    Add { text: String },
    /// List all notes
    List,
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

pub fn add(store: &Store, text: &str) -> Result<()> {
    let id = store.add_note(text)?;
    println!("added note {id}");
    Ok(())
}

pub fn list(store: &Store) -> Result<()> {
    for note in store.list_notes()? {
        println!("{}\t{}\t{}", note.id, note.created_at, note.text);
    }
    Ok(())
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
