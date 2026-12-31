use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use hermes_runtime::storage::{
    backup_sessions, migrate_session_copy, recover_unfinished_turns, SessionStore,
    TranscriptOptions,
};

#[derive(Subcommand)]
pub enum Command {
    /// List recent sessions, newest first (scoped to the current directory by default).
    List {
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        limit: u32,
        /// Show sessions from all project directories instead of only the current directory.
        #[arg(short = 'a', long)]
        all: bool,
        /// Filter sessions to a specific project directory instead of the current directory.
        #[arg(long, value_name = "PATH", conflicts_with = "all")]
        cwd: Option<PathBuf>,
    },
    /// Print a stored transcript as JSON.
    Show {
        id: String,
        /// Include archived and rewound rows.
        #[arg(long)]
        all: bool,
        /// Show the last segment on the compression chain.
        #[arg(long)]
        follow_compression: bool,
    },
    /// Find stored messages with an SQLite FTS5 query and print matches as JSON.
    Search {
        query: String,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        limit: u32,
    },
    /// Migrate a copy of the profile's schema 32 database with FTS layout 3.
    Migrate {
        /// New database file in an existing directory.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
    },
    /// Copy the session database, also while it is in use.
    Backup {
        /// New database file (default: a dated file in the profile's `backups` folder).
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
}

pub fn run(home: &Path, command: Command) -> Result<(), String> {
    if !matches!(command, Command::Migrate { .. }) {
        recover_unfinished_turns(home);
    }
    let mut output = io::stdout().lock();
    match command {
        Command::Show {
            id,
            all,
            follow_compression,
        } => {
            let store = SessionStore::open_read_only(home).map_err(|error| error.to_string())?;
            let transcript = store
                .transcript(
                    &id,
                    TranscriptOptions {
                        include_inactive: all,
                        follow_compression,
                    },
                )
                .map_err(|error| error.to_string())?;
            serde_json::to_writer(&mut output, &transcript)
        }
        Command::List { limit, all, cwd } => {
            let store = SessionStore::open_read_only(home).map_err(|error| error.to_string())?;
            let filter_dir = if all {
                None
            } else {
                Some(cwd.unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                }))
            };
            for session in store
                .recent_in_cwd(limit, None, filter_dir.as_deref())
                .map_err(|error| error.to_string())?
            {
                let text = session
                    .title
                    .or(session.preview)
                    .unwrap_or_default()
                    .replace('\n', " ");
                if all {
                    let project = session
                        .cwd
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|p| {
                            format!(
                                "[{}]  ",
                                hermes_runtime::paths::short_project_label(Path::new(p))
                            )
                        })
                        .unwrap_or_default();
                    writeln!(
                        output,
                        "{}  {:>4} msgs  {}  {}{}",
                        session.id,
                        session.message_count,
                        session.model.unwrap_or_default(),
                        project,
                        text
                    )
                    .map_err(|error| error.to_string())?;
                } else {
                    writeln!(
                        output,
                        "{}  {:>4} msgs  {}  {}",
                        session.id,
                        session.message_count,
                        session.model.unwrap_or_default(),
                        text
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            return Ok(());
        }
        Command::Search { query, limit } => {
            let store = SessionStore::open_read_only(home).map_err(|error| error.to_string())?;
            let hits = store
                .search(&query, limit)
                .map_err(|error| error.to_string())?;
            serde_json::to_writer(&mut output, &hits)
        }
        Command::Backup {
            output: destination,
        } => {
            let made =
                backup_sessions(home, destination.as_deref()).map_err(|error| error.to_string())?;
            return writeln!(output, "Session database copied to {}", made.display())
                .map_err(|error| error.to_string());
        }
        Command::Migrate {
            output: destination,
        } => {
            migrate_session_copy(home, &destination).map_err(|error| error.to_string())?;
            return writeln!(
                output,
                "Migrated session database to {}",
                destination.display()
            )
            .map_err(|error| error.to_string());
        }
    }
    .map_err(|error| error.to_string())?;
    writeln!(output).map_err(|error| error.to_string())
}
