//! Command-line interface: argument definitions and the non-interactive
//! command handlers.

use std::path::PathBuf;

use anyhow::Result;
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
