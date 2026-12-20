//! The background sync service: one thread runs passes, triggered by file
//! system events, by the server's change feed (long polling) and by a
//! periodic rescan. Callers read its state with [`SyncHandle::snapshot`].

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use notify::{RecursiveMode, Watcher};

use crate::api::{Api, is_offline};
use crate::engine::{Engine, Event, Sink};
use crate::local;
use crate::progress::{Activity, Progress, is_interrupted};
use crate::state::StateDb;

const RESCAN: Duration = Duration::from_secs(300);
const DEBOUNCE: Duration = Duration::from_millis(800);
const RECENT: usize = 50;

#[derive(Clone, Debug)]
pub struct Settings {
    pub server: String,
    pub token: String,
    pub folder: PathBuf,
    /// The client's state database (one per folder).
    pub state_path: PathBuf,
    /// Names conflict copies.
    pub device: String,
    /// The server directory the folder syncs with (default: all of it).
    pub mapping: crate::Mapping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Syncing,
    Idle,
    Paused,
    Offline(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub phase: Phase,
    /// Unix ms of the last pass that finished.
    pub last_sync: Option<i64>,
    pub synced_files: u64,
    /// What the pass at hand is doing; `None` between passes.
    pub activity: Option<Activity>,
    /// Newest first.
    pub recent: VecDeque<Event>,
}

enum Cmd {
    Trigger,
    Pause(bool),
    Stop,
}

pub struct SyncHandle {
    tx: Sender<Cmd>,
    snap: Arc<Mutex<Snapshot>>,
    progress: Progress,
    /// For counting the files while a pass runs.
    count: Mutex<StateDb>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl SyncHandle {
    /// Starts syncing `settings.folder`. `on_event` sees every event as it
    /// happens (also kept in the snapshot's `recent`).
    pub fn start(settings: Settings, on_event: Option<Sink>) -> anyhow::Result<Self> {
        Self::start_with(settings, on_event, None)
    }

    /// Like [`Self::start`], keeping files as placeholders through
    /// `on_demand` (Windows' cloud files) instead of downloading them.
    pub fn start_with(
        settings: Settings,
        on_event: Option<Sink>,
        on_demand: Option<Box<dyn crate::OnDemand>>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(settings.folder.is_dir(), "{} is not a folder", settings.folder.display());
        let folder = settings.folder.canonicalize()?;
        let mut state = StateDb::open(&settings.state_path)?;
        // A different server directory makes the old bases meaningless too.
        // (Unchanged for the whole server: existing state stays valid.)
        let mut identity = folder.to_string_lossy().into_owned();
        if !settings.mapping.remote.is_empty() {
            identity = format!("{identity}
{}", settings.mapping.remote);
        }
        let fresh = state.bind(&settings.server, &identity)?;
        if fresh {
            tracing::info!("server or folder changed: merging afresh");
        }
        let count = Mutex::new(StateDb::open(&settings.state_path)?);
        let api = Api::new(&settings.server, &settings.token);

        // What the last run showed, so a restart (or a reinstall) starts
        // with it instead of an empty history.
        let saved_at = saved_path(&settings.state_path);
        let mut saved = if fresh { Saved::default() } else { Saved::load(&saved_at) };
        if saved.recent.is_empty() {
            saved.recent = rebuilt_history(&state);
        }
        let snap = Arc::new(Mutex::new(Snapshot {
            phase: Phase::Starting,
            last_sync: saved.last_sync,
            synced_files: state.count().unwrap_or(0),
            activity: None,
            recent: saved.recent,
        }));
        let sink: Sink = {
            let snap = snap.clone();
            Arc::new(move |e: &Event| {
                if let Some(f) = &on_event {
                    f(e);
                }
                let mut s = snap.lock().unwrap();
                s.recent.push_front(e.clone());
                s.recent.truncate(RECENT);
            })
        };
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new(folder.clone(), api.clone(), state, settings.device.clone(), sink);
        engine.set_mapping(settings.mapping.clone());
        if let Some(provider) = on_demand {
            engine.set_on_demand(provider);
        }
        let cursor = Arc::new(AtomicI64::new(engine.cursor()));
        let progress = engine.progress();

        // Long polling: wake the worker when the server has news.
        {
            let (tx, stop, cursor) = (tx.clone(), stop.clone(), cursor.clone());
            thread::Builder::new().name("tide-poll".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match api.changes(cursor.load(Ordering::Relaxed), 50) {
                        Ok(resp) if !resp.entries.is_empty() => {
                            if tx.send(Cmd::Trigger).is_err() {
                                return;
                            }
                            // Give the pass time to move the cursor.
                            thread::sleep(Duration::from_secs(2));
                        }
                        Ok(_) => {}
                        Err(_) => thread::sleep(Duration::from_secs(15)),
                    }
                }
            })?;
        }

        let worker = {
            let (tx, snap) = (tx.clone(), snap.clone());
            thread::Builder::new()
                .name("tide-sync".into())
                .spawn(move || worker(engine, folder, rx, tx, snap, cursor, saved_at))?
        };
        Ok(Self { tx, snap, progress, count, stop, worker: Some(worker) })
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut s = self.snap.lock().unwrap().clone();
        if s.phase == Phase::Syncing {
            s.activity = Some(self.progress.activity());
            // The worker counts when a pass ends, which may take hours.
            if let Ok(n) = self.count.lock().unwrap().count() {
                s.synced_files = n;
            }
        }
        s
    }

    pub fn sync_now(&self) {
        let _ = self.tx.send(Cmd::Trigger);
    }

    /// Pausing interrupts the pass at hand; what it uploaded is kept, and
    /// resuming goes on from there.
    pub fn set_paused(&self, paused: bool) {
        self.progress.interrupt(paused);
        let _ = self.tx.send(Cmd::Pause(paused));
    }

    /// Stops, interrupting the pass at hand.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.progress.interrupt(true);
        let _ = self.tx.send(Cmd::Stop);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker(
    mut engine: Engine,
    folder: PathBuf,
    rx: mpsc::Receiver<Cmd>,
    tx: Sender<Cmd>,
    snap: Arc<Mutex<Snapshot>>,
    cursor: Arc<AtomicI64>,
    saved: PathBuf,
) {
    let save = || {
        let s = snap.lock().unwrap();
        Saved { last_sync: s.last_sync, recent: s.recent.clone() }.store(&saved);
    };
    let set_phase = |p: Phase| snap.lock().unwrap().phase = p;

    // Local changes: wake on any event outside our own temporaries.
    let watcher = {
        let tx = tx.clone();
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                let ours = ev.paths.iter().all(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(local::TMP_PREFIX))
                });
                if !ours {
                    let _ = tx.send(Cmd::Trigger);
                }
            }
        })
        .and_then(|mut w| w.watch(&folder, RecursiveMode::Recursive).map(|_| w))
    };
    if let Err(e) = &watcher {
        tracing::warn!("watching {} failed ({e}); relying on periodic rescans", folder.display());
    }

    let mut paused = false;
    let mut due = true;
    let mut wait = RESCAN;
    let mut failures = 0u32;
    loop {
        if due && !paused {
            due = false;
            set_phase(Phase::Syncing);
            match engine.pass() {
                Ok(stats) => {
                    failures = 0;
                    let mut s = snap.lock().unwrap();
                    s.phase = Phase::Idle;
                    s.last_sync = Some(chrono::Utc::now().timestamp_millis());
                    s.synced_files = engine.synced_files();
                    drop(s);
                    wait = if stats.dirty { Duration::from_secs(3) } else { RESCAN };
                }
                // The command that interrupted it comes next.
                Err(e) if is_interrupted(&e) => {
                    snap.lock().unwrap().synced_files = engine.synced_files();
                    due = true;
                    wait = RESCAN;
                }
                Err(e) => {
                    failures += 1;
                    let msg = format!("{e:#}");
                    tracing::warn!("pass failed: {msg}");
                    set_phase(if is_offline(&e) { Phase::Offline(msg) } else { Phase::Error(msg) });
                    // 5s, 10s, 20s ... up to 5 minutes.
                    wait = Duration::from_secs((5u64 << failures.min(6)).min(300));
                }
            }
            cursor.store(engine.cursor(), Ordering::Relaxed);
            save();
        }

        let cmd = rx.recv_timeout(wait);
        match cmd {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return save(),
            Err(RecvTimeoutError::Timeout) => due = true,
            Ok(Cmd::Pause(p)) => {
                paused = p;
                if p {
                    set_phase(Phase::Paused);
                } else {
                    set_phase(Phase::Syncing);
                    due = true;
                }
            }
            Ok(Cmd::Trigger) => {
                // Let a burst of changes settle into one pass.
                loop {
                    match rx.recv_timeout(DEBOUNCE) {
                        Ok(Cmd::Trigger) => continue,
                        Ok(Cmd::Pause(p)) => {
                            paused = p;
                            set_phase(if p { Phase::Paused } else { Phase::Syncing });
                        }
                        Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return save(),
                        Err(RecvTimeoutError::Timeout) => break,
                    }
                }
                due = true;
            }
        }
    }
}

/// The status page's history: kept next to the state database, in
/// `<id>.db.status.json`, across restarts and reinstalls.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    #[serde(default)]
    last_sync: Option<i64>,
    #[serde(default)]
    recent: VecDeque<Event>,
}

/// The newest files of the state database as [`EventKind::Synced`] events:
/// a history for a client that kept none (versions before it was saved).
fn rebuilt_history(state: &StateDb) -> VecDeque<Event> {
    let mut all = state.all().unwrap_or_default();
    all.sort_by_key(|(_, b)| std::cmp::Reverse(b.lmtime));
    all.into_iter()
        .take(RECENT)
        .map(|(_, b)| Event { kind: crate::EventKind::Synced, path: b.path, detail: String::new(), at: b.lmtime })
        .collect()
}

/// Where [`Saved`] lives for the state database at `state_path`.
pub fn saved_path(state_path: &std::path::Path) -> PathBuf {
    let mut p = state_path.as_os_str().to_owned();
    p.push(".status.json");
    PathBuf::from(p)
}

impl Saved {
    fn load(path: &std::path::Path) -> Saved {
        let mut s: Saved = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.recent.truncate(RECENT);
        s
    }

    /// Written whole to a temporary file first: a crash leaves the old one.
    fn store(&self, path: &std::path::Path) {
        let Ok(json) = serde_json::to_vec(self) else { return };
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        if std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
            tracing::warn!("saving the sync history to {} failed", path.display());
        }
    }
}

/// Where a folder's state database lives by default:
/// `%LOCALAPPDATA%\tide\state\<id>.db` (`~/.local/share/tide/state` elsewhere),
/// `<id>` derived from the folder's path.
pub fn default_state_path(folder: &std::path::Path) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    let id = blake3::hash(folder.to_string_lossy().to_lowercase().as_bytes()).to_hex();
    base.join("tide").join("state").join(format!("{}.db", &id[..16]))
}

/// This computer's name, for conflict copies.
pub fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "device".into())
}
