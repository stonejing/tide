use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tide_server::{
    HISTORY_VERSIONS, Server, ServerConfig, backup_db, dav, export_files, load_or_create_token, read_token, router,
    verify_store,
};

#[derive(Parser)]
#[command(version, about = "tide sync server")]
struct Cli {
    /// Data directory: the index and the chunk store.
    #[arg(long, env = "TIDE_DATA", default_value = "/srv/tide")]
    data: PathBuf,
    /// Access token passed directly via flag or TIDE_TOKEN (overrides --token-file).
    #[arg(long, env = "TIDE_TOKEN")]
    token: Option<String>,
    /// File holding the access token clients send (one line, 16+ characters).
    /// `serve` and `token` make it with a random token if it is not there.
    #[arg(long, env = "TIDE_TOKEN_FILE", default_value = "/etc/tide/token")]
    token_file: PathBuf,
    /// Number of previous versions to keep per file.
    #[arg(long, env = "TIDE_HISTORY_VERSIONS", default_value_t = HISTORY_VERSIONS)]
    history_versions: i64,
    /// Days to keep deleted files in the trash before GC removes them.
    #[arg(long, env = "TIDE_TRASH_DAYS", default_value_t = 30)]
    trash_days: u64,
    #[command(subcommand)]
    command: Option<Command>,
}

const DEFAULT_LISTEN: &str = "127.0.0.1:18130";

#[derive(Subcommand)]
enum Command {
    /// Serve the API (the default).
    Serve {
        #[arg(long, env = "TIDE_LISTEN", default_value = DEFAULT_LISTEN)]
        listen: String,
    },
    /// Remove expired history and unreferenced chunks now, then exit.
    Gc,
    /// Print the access token, making one if there is none yet.
    Token,
    /// Manage the passwords other apps use to reach files over WebDAV. Works
    /// while the server runs; changes apply at once.
    Dav {
        #[command(subcommand)]
        command: DavCommand,
    },
    /// Export all live files from the chunk store into a plain folder tree.
    Export {
        /// Destination directory to write plain files into.
        dest: PathBuf,
    },
    /// Verify every chunk in the store against its BLAKE3 checksum.
    Verify,
    /// Create a consistent online hot backup of tide.db (safe while running).
    Backup {
        /// Destination SQLite file path (must not already exist).
        dest: PathBuf,
    },
}

#[derive(Subcommand)]
enum DavCommand {
    /// Make a password for an app and print it (it cannot be shown again).
    Add {
        /// The user name the app logs in with: letters, digits, `-`, `_`, `.`.
        name: String,
        /// Give access to this folder only (default: everything).
        #[arg(long, default_value = "")]
        dir: String,
        /// Allow reading only.
        #[arg(long)]
        read_only: bool,
    },
    /// List the passwords' names and what they give access to.
    List,
    /// Revoke an app's password.
    Remove { name: String },
}

fn dav_command(data: &std::path::Path, command: DavCommand) -> anyhow::Result<()> {
    let passwords = dav::Passwords::open(data)?;
    match command {
        DavCommand::Add { name, dir, read_only } => {
            let password = passwords.add(&name, &dir, read_only)?;
            println!("user:     {name}\npassword: {password}");
        }
        DavCommand::List => {
            for p in passwords.list()? {
                println!("{}\t/{}\t{}", p.name, p.dir, if p.read_only { "read-only" } else { "read-write" });
            }
        }
        DavCommand::Remove { name } => {
            anyhow::ensure!(passwords.remove(&name)?, "no password named {name}");
            println!("removed {name}");
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let command = cli.command.unwrap_or_else(|| Command::Serve {
        listen: std::env::var("TIDE_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into()),
    });
    // Apart from the server: opening that clears uploads in progress.
    let command = match command {
        Command::Dav { command } => return dav_command(&cli.data, command),
        Command::Token => {
            if let Some(t) = cli.token.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                println!("{t}");
            } else {
                println!("{}", load_or_create_token(&cli.token_file)?.0);
            }
            return Ok(());
        }
        Command::Export { dest } => {
            let (files, bytes) = export_files(&cli.data, &dest)?;
            println!("exported {files} files ({bytes} bytes) to {}", dest.display());
            return Ok(());
        }
        Command::Verify => {
            let report = verify_store(&cli.data)?;
            println!(
                "checked {} files, {} chunks: {} missing, {} corrupt",
                report.files_checked,
                report.chunks_checked,
                report.missing_chunks.len(),
                report.corrupt_chunks.len()
            );
            for h in &report.missing_chunks {
                eprintln!("missing chunk: {h}");
            }
            for h in &report.corrupt_chunks {
                eprintln!("corrupt chunk: {h}");
            }
            anyhow::ensure!(
                report.missing_chunks.is_empty() && report.corrupt_chunks.is_empty(),
                "store verification failed"
            );
            return Ok(());
        }
        Command::Backup { dest } => {
            backup_db(&cli.data, &dest)?;
            println!("backed up database to {}", dest.display());
            return Ok(());
        }
        other => other,
    };
    let token = if let Some(t) = cli.token.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        t.to_owned()
    } else if matches!(command, Command::Serve { .. }) {
        let (token, made) = load_or_create_token(&cli.token_file)?;
        if made {
            tracing::info!("made an access token in {}; `tide-server token` prints it", cli.token_file.display());
        }
        token
    } else {
        read_token(&cli.token_file)?
    };
    let config = ServerConfig {
        history_versions: cli.history_versions,
        trash_retention: Duration::from_secs(cli.trash_days.saturating_mul(24 * 3600)),
    };
    let server = Server::open_with_config(&cli.data, token, config)?;

    match command {
        Command::Dav { .. } | Command::Token | Command::Export { .. } | Command::Verify | Command::Backup { .. } => {
            unreachable!("handled above")
        }
        Command::Gc => {
            let (n, bytes) = server.gc()?;
            println!("removed {n} chunks, {} MiB", bytes / (1024 * 1024));
            Ok(())
        }
        Command::Serve { listen } => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(16)
            .enable_all()
            .build()?
            .block_on(async move {
                let gc_server = server.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(6 * 3600));
                    loop {
                        tick.tick().await;
                        let s = gc_server.clone();
                        match tokio::task::spawn_blocking(move || s.gc()).await {
                            Ok(Ok((n, bytes))) if n > 0 => {
                                tracing::info!("gc: removed {n} chunks, {bytes} bytes")
                            }
                            Ok(Err(e)) => tracing::error!("gc: {e:#}"),
                            _ => {}
                        }
                    }
                });
                let listener = tokio::net::TcpListener::bind(&listen)
                    .await
                    .with_context(|| format!("listening on {listen}"))?;
                tracing::info!("tide-server {} on {listen}, data in {}", env!("CARGO_PKG_VERSION"), cli.data.display());
                axum::serve(listener, router(server))
                    .with_graceful_shutdown(shutdown())
                    .await?;
                Ok(())
            }),
    }
}

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing the SIGTERM handler");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
