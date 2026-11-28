use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rusqlite::Connection;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Path to the SQLite database file
    #[arg(long, env = "MAESTRO_DB", default_value = "maestro.db")]
    db: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add a note
    Add { text: String },
    /// List all notes
    List,
}

fn open(path: &PathBuf) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("opening database {}", path.display()))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS notes (
            id         INTEGER PRIMARY KEY,
            text       TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )?;
    Ok(conn)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let conn = open(&cli.db)?;

    match cli.command {
        Command::Add { text } => {
            conn.execute("INSERT INTO notes (text) VALUES (?1)", [&text])?;
            println!("added note {}", conn.last_insert_rowid());
        }
        Command::List => {
            let mut stmt = conn.prepare("SELECT id, text, created_at FROM notes ORDER BY id")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (id, text, created_at) = row?;
                println!("{id}\t{created_at}\t{text}");
            }
        }
    }

    Ok(())
}
