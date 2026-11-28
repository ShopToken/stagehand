use anyhow::Result;
use clap::Parser;
use maestro::Store;

mod cli;
mod tui;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let args = Cli::parse();
    let db = match args.db {
        Some(path) => path,
        None => Store::default_path()?,
    };
    let store = Store::open(&db)?;

    match args.command {
        Command::Add { text } => cli::add(&store, &text),
        Command::List => cli::list(&store),
        Command::Tui => tui::run(&store),
    }
}
