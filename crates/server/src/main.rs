use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tide_server::{Server, router};

#[derive(Parser)]
#[command(version, about = "tide sync server")]
struct Cli {
    /// Data directory: the index and the chunk store.
    #[arg(long, env = "TIDE_DATA", default_value = "/srv/tide")]
    data: PathBuf,
    /// File holding the access token clients send (one line, 16+ characters).
    #[arg(long, env = "TIDE_TOKEN_FILE", default_value = "/etc/tide/token")]
    token_file: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the API (the default).
    Serve {
        #[arg(long, env = "TIDE_LISTEN", default_value = "127.0.0.1:18130")]
        listen: String,
    },
    /// Remove expired history and unreferenced chunks now, then exit.
    Gc,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let token = std::fs::read_to_string(&cli.token_file)
        .with_context(|| format!("reading the token from {}", cli.token_file.display()))?
        .trim()
        .to_owned();
    let server = Server::open(&cli.data, token)?;

    match cli.command.unwrap_or(Command::Serve { listen: "127.0.0.1:18130".into() }) {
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
