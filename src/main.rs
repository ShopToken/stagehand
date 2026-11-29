use anyhow::Result;
use clap::Parser;
use maestro::Store;

mod cli;
mod tui;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let args = Cli::parse();
    // Opened on demand: `setup` doesn't touch the database.
    let open_store = || -> Result<Store> {
        let db = match &args.db {
            Some(path) => path.clone(),
            None => Store::default_path()?,
        };
        Store::open(&db)
    };

    match args.command {
        Command::Add { text } => cli::add(&open_store()?, &text),
        Command::List => cli::list(&open_store()?),
        Command::Tui => tui::run(&open_store()?),
        Command::Setup { remove } => cli::setup(remove),
        Command::Config { command } => cli::config(&open_store()?, command),
    }
}
