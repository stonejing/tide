//! Headless tide client: `tide --server URL --token-file F --folder DIR`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tide_sync::api::Api;
use tide_sync::state::StateDb;
use tide_sync::runner::{default_state_path, device_name};
use tide_sync::{Engine, Event, Settings, SyncHandle};

#[derive(Parser)]
#[command(version, about = "Sync a folder with a tide server")]
struct Cli {
    #[arg(long, env = "TIDE_SERVER")]
    server: String,
    /// The access token (prefer --token-file or TIDE_TOKEN).
    #[arg(long, env = "TIDE_TOKEN", hide_env_values = true)]
    token: Option<String>,
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[arg(long)]
    folder: PathBuf,
    /// The server directory to sync the folder with (default: the whole
    /// server), e.g. `文档`.
    #[arg(long, default_value = "")]
    remote: String,
    /// State database (default: in %LOCALAPPDATA%\tide\state, named after
    /// the folder).
    #[arg(long)]
    state: Option<PathBuf>,
    /// Run one pass and exit.
    #[arg(long)]
    once: bool,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let token = match (&cli.token, &cli.token_file) {
        (Some(t), _) => t.clone(),
        (None, Some(f)) => std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?,
        (None, None) => anyhow::bail!("give --token-file or TIDE_TOKEN"),
    };
    let folder = cli.folder.canonicalize().with_context(|| format!("{} not found", cli.folder.display()))?;
    let state_path = cli.state.unwrap_or_else(|| default_state_path(&folder));
    let device = device_name();
    let print: Arc<dyn Fn(&Event) + Send + Sync> = Arc::new(|e: &Event| {
        if e.detail.is_empty() {
            println!("{:?}\t{}", e.kind, e.path);
        } else {
            println!("{:?}\t{}\t{}", e.kind, e.path, e.detail);
        }
    });

    if cli.once {
        let api = Api::new(&cli.server, &token);
        api.ping()?;
        let mut state = StateDb::open(&state_path)?;
        state.bind(&cli.server, &folder.to_string_lossy())?;
        let mut engine = Engine::new(folder, api, state, device, print);
        engine.set_mapping(tide_sync::Mapping::new(&cli.remote, []));
        let stats = engine.pass()?;
        println!(
            "done: {} up, {} down, {} deleted, {} conflicts, {} errors",
            stats.uploaded, stats.downloaded, stats.deleted, stats.conflicts, stats.errors
        );
        return Ok(());
    }

    let handle = SyncHandle::start(
        Settings { server: cli.server, token, folder, state_path, device, mapping: tide_sync::Mapping::new(&cli.remote, []) },
        Some(print),
    )?;
    let mut last = None;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let phase = handle.snapshot().phase;
        if last.as_ref() != Some(&phase) {
            eprintln!("[{phase:?}]");
            last = Some(phase);
        }
    }
}
