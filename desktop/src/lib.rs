//! Tide's desktop client: a window to connect folders to a tide server and
//! watch them sync, and a tray icon that keeps syncing after the window
//! closes. The sync itself runs on `tide_sync`'s background threads; the UI
//! reads its snapshots twice a second.
//!
//! This file holds the sync services and the app's state ([`Ctx`]); the
//! window's content is in `pages`, made of the pieces in `ui`.

mod config;
mod pages;
mod preview;
mod ui;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use nsh_core::desktop::{QuitMode, TitleBarOptions, TitleBarStyle, WindowAttributes};
use nsh_core::element::desktop::{
    MenuItem, current_window, launch_at_login, quit, set_launch_at_login, set_quit_mode, set_tray, tray, window,
};
use nsh_core::element::{Owner, Tokens};
use nsh_core::file_dialog::OpenDialog;
use nsh_core::prelude::*;
use tide_proto::path_key;
use tide_sync::api::Api;
use tide_sync::runner::{default_state_path, device_name};
use tide_sync::{Activity, EventKind, Mapping, Phase, Settings, Snapshot, Step, SyncHandle};

pub use config::Config;

/// One synced folder's running service. Their calls are thread-safe and cheap.
struct Running {
    /// The local folder, as in the settings.
    local: String,
    handle: SyncHandle,
}

static SYNC: Mutex<Vec<Running>> = Mutex::new(Vec::new());
/// Folders that could not start, shown on the status screen.
static PROBLEMS: Mutex<String> = Mutex::new(String::new());

/// The name a folder goes by: its own name, or the path for a drive root.
fn folder_name(local: &str) -> String {
    let p = std::path::Path::new(local);
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| local.to_owned())
}

/// For the uninstaller: unregisters this user's sync roots (Windows removes
/// their placeholders; downloaded files stay) and the navigation-pane
/// entries. The settings in %APPDATA%\tide stay for a reinstall.
pub fn uninstall() {
    cloud::stop();
}

/// Shows a folder in File Explorer. (ShellExecute's "open", behind nsh's
/// `open_path`, did nothing for sync folders.)
fn open_folder(local: String) {
    #[cfg(windows)]
    {
        if let Err(e) = std::process::Command::new("explorer.exe").arg(&local).spawn() {
            *PROBLEMS.lock().unwrap() = format!("打不开 {local}：{e}");
        }
    }
    #[cfg(not(windows))]
    spawn(async move {
        let _ = open_path(local).await;
    });
}

/// Starts syncing every configured folder. Each one syncs with its server
/// directory, leaving out the directories other folders here sync.
fn start_sync(cfg: &Config) -> Result<(), String> {
    if preview::on() {
        return Ok(());
    }
    stop_sync();
    let folders: Vec<(PathBuf, &config::Folder)> = cfg
        .folders
        .iter()
        .map(|f| {
            let p = PathBuf::from(&f.local);
            (p.canonicalize().unwrap_or(p), f)
        })
        .collect();
    // Registrations of folders no longer synced (or of all, with files on
    // demand off) go first: a folder registered the old way is re-registered.
    cloud::prune(if cfg.on_demand { folders.iter().map(|(p, _)| p.clone()).collect() } else { Vec::new() });

    let mut running = Vec::new();
    let mut problems = Vec::new();
    for (path, f) in &folders {
        let exclude = cfg
            .folders
            .iter()
            .filter(|o| {
                !std::ptr::eq(*o, *f)
                    && tide_sync::mapping::within(&o.remote, &f.remote)
                    && path_key(&o.remote) != path_key(&f.remote)
            })
            .map(|o| o.remote.clone());
        let settings = Settings {
            server: cfg.server.clone(),
            token: cfg.token.clone(),
            state_path: default_state_path(path),
            folder: path.clone(),
            device: device_name(),
            mapping: Mapping::new(&f.remote, exclude),
        };
        let shown = if f.remote.is_empty() { "Tide".to_string() } else { format!("Tide - {}", folder_name(&f.local)) };
        let provider = if cfg.on_demand { cloud::start(&settings, &shown) } else { None };
        match SyncHandle::start_with(settings, None, provider) {
            Ok(h) => {
                if cfg.paused {
                    h.set_paused(true);
                }
                running.push(Running { local: f.local.clone(), handle: h });
            }
            Err(e) => problems.push(format!("{}：{e:#}", f.local)),
        }
    }
    *PROBLEMS.lock().unwrap() = problems.join("\n");
    let none = running.is_empty();
    *SYNC.lock().unwrap() = running;
    if none && !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    Ok(())
}

/// Stops the sync services (after the app's event loop ends).
pub fn shutdown() {
    stop_sync();
}

fn stop_sync() {
    // Join outside the lock.
    let old = std::mem::take(&mut *SYNC.lock().unwrap());
    for r in old {
        r.handle.stop();
    }
    cloud::disconnect();
}

fn with_sync(f: impl Fn(&SyncHandle)) {
    for r in SYNC.lock().unwrap().iter() {
        f(&r.handle);
    }
}

/// What one folder's service reports.
#[derive(Clone)]
struct FolderState {
    local: String,
    snap: Snapshot,
}

fn states() -> Vec<FolderState> {
    let running = SYNC.lock().unwrap();
    running.iter().map(|r| FolderState { local: r.local.clone(), snap: r.handle.snapshot() }).collect()
}

/// Files on demand: each folder as a Windows sync root (placeholders,
/// Explorer status icons, "Always keep on this device" / "Free up space").
#[cfg(windows)]
mod cloud {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use tide_cloud::{CloudFolder, SyncRoot};
    use tide_sync::api::Api;
    use tide_sync::runner::default_state_path;
    use tide_sync::{OnDemand, Settings};

    static CONNECTIONS: Mutex<Vec<CloudFolder>> = Mutex::new(Vec::new());

    /// The provider managing `folder`, when it is not Tide (OneDrive, say).
    pub fn foreign(folder: &Path) -> Option<String> {
        tide_cloud::foreign_root(folder)
    }

    /// Registers and connects the folder; `None` (a full download of every
    /// file) when Windows will not have it: inside OneDrive's folder, on a
    /// FAT drive.
    pub fn start(settings: &Settings, name: &str) -> Option<Box<dyn OnDemand>> {
        if let Some(other) = foreign(&settings.folder) {
            log::info!("{} is managed by {other}: syncing it in full", settings.folder.display());
            return None;
        }
        let result = (|| -> anyhow::Result<_> {
            let root = SyncRoot::for_folder(&settings.folder)?;
            let icon = format!("{},0", std::env::current_exe()?.display());
            // Windows adds it to the navigation pane, under `name`.
            root.register(&settings.folder, name, &icon)?;
            tide_cloud::connect(&settings.folder, Api::new(&settings.server, &settings.token), settings.state_path.clone())
        })();
        match result {
            Ok((connection, provider)) => {
                CONNECTIONS.lock().unwrap().push(connection);
                Some(provider)
            }
            Err(e) => {
                log::warn!("files on demand are off for {}: {e:#}", settings.folder.display());
                None
            }
        }
    }

    pub fn disconnect() {
        CONNECTIONS.lock().unwrap().clear();
    }

    /// Unregisters Tide's sync roots except those of `keep` (as registered
    /// now), and their navigation pane entries.
    pub fn prune(keep: Vec<PathBuf>) {
        if crate::preview::on() {
            return;
        }
        for (root, folder) in tide_cloud::tide_roots() {
            if keep.iter().any(|k| same(k, &folder)) && root.is_for(&folder) {
                continue;
            }
            if let Err(e) = release(&root, &folder) {
                log::warn!("unregistering {}: {e:#}", folder.display());
            }
        }
        tide_cloud::nav::cleanup();
    }

    /// Turns files on demand off for every folder: downloaded files stay
    /// as plain files, placeholders go.
    pub fn stop() {
        disconnect();
        prune(Vec::new());
    }

    /// Unregisters `folder`. Windows deletes its placeholders, so its sync
    /// state goes too: kept, the next sync of that folder would take the
    /// vanished placeholders for deletions and delete them on the server.
    fn release(root: &SyncRoot, folder: &Path) -> anyhow::Result<()> {
        root.unregister()?;
        let state = default_state_path(&folder.canonicalize().unwrap_or(folder.to_path_buf()));
        for suffix in ["", "-wal", "-shm", ".status.json"] {
            let mut p = state.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }

    fn same(a: &Path, b: &Path) -> bool {
        let norm = |p: &Path| {
            let s = p.to_string_lossy().to_lowercase();
            s.strip_prefix(r"\\?\").map(str::to_owned).unwrap_or(s).trim_end_matches('\\').to_owned()
        };
        norm(a) == norm(b)
    }
}

#[cfg(not(windows))]
mod cloud {
    use std::path::{Path, PathBuf};

    pub fn foreign(_: &Path) -> Option<String> {
        None
    }
    pub fn start(_: &tide_sync::Settings, _: &str) -> Option<Box<dyn tide_sync::OnDemand>> {
        None
    }
    pub fn disconnect() {}
    pub fn prune(_: Vec<PathBuf>) {}
    pub fn stop() {}
}

/// A folder's state, or all of them together, without the error's text.
/// Ordered by how pressing it is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
enum Status {
    Idle,
    Paused,
    #[default]
    Starting,
    Syncing,
    Offline,
    Error,
}

impl Status {
    fn of(phase: &Phase) -> Status {
        match phase {
            Phase::Starting => Status::Starting,
            Phase::Syncing => Status::Syncing,
            Phase::Idle => Status::Idle,
            Phase::Paused => Status::Paused,
            Phase::Offline(_) => Status::Offline,
            Phase::Error(_) => Status::Error,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Status::Starting => "启动中",
            Status::Syncing => "正在同步",
            Status::Idle => "已同步",
            Status::Paused => "已暂停",
            Status::Offline => "连不上服务器",
            Status::Error => "同步出错",
        }
    }
}

/// What a folder's row and page show of its state.
#[derive(Clone, PartialEq, Default)]
struct Info {
    local: String,
    status: Status,
    /// What went wrong, "" when nothing did.
    problem: String,
    files: u64,
    last: String,
    /// The pass at hand, `None` between passes.
    doing: Option<Doing>,
}

/// What a folder's running pass is at, worded for the pages.
#[derive(Clone, PartialEq, Default)]
struct Doing {
    /// `正在上传`, say.
    verb: &'static str,
    glyph: &'static str,
    /// The file at hand, "" while looking for changes.
    path: String,
    /// How much of that file is done (0 to 1).
    part: f32,
    /// `1.2 GB / 1.9 GB · 63% · 1.7 MB/s`.
    amount: String,
    /// `第 21 个，共 96 个 · 总共 3.1 GB / 32 GB · 约剩 4 小时 40 分钟`.
    overall: String,
    /// `21/96`, "" when the number of files is not known.
    count: String,
}

impl Doing {
    fn of(a: &Activity) -> Doing {
        let (verb, glyph) = match a.step {
            Step::Checking => ("正在检查改动", "refresh"),
            Step::Reading => ("正在读取，准备上传", "file"),
            Step::Uploading => ("正在上传", "up"),
            Step::Downloading => ("正在下载", "down"),
        };
        if a.path.is_empty() {
            return Doing { verb, glyph, ..Doing::default() };
        }
        let part = if a.size == 0 { 0.0 } else { (a.done as f64 / a.size as f64).min(1.0) };
        let mut amount = format!("{} / {} · {}%", bytes(a.done), bytes(a.size), (part * 100.0) as u32);
        // Reading is local: no speed to tell.
        if a.step != Step::Reading {
            amount += &format!(" · {}/s", bytes(a.speed));
        }
        let (mut overall, mut count) = (String::new(), String::new());
        if a.files_total > 0 {
            let nth = (a.files_done + 1).min(a.files_total);
            count = format!("{nth}/{}", a.files_total);
            overall = format!(
                "第 {nth} 个，共 {} 个 · 总共 {} / {}",
                a.files_total,
                bytes(a.bytes_done),
                bytes(a.bytes_total)
            );
            let left = a.bytes_total.saturating_sub(a.bytes_done);
            if a.speed > 0 && left > 0 {
                overall += &format!(" · 约剩 {}", duration(left / a.speed));
            }
        }
        Doing { verb, glyph, path: a.path.clone(), part: part as f32, amount, overall, count }
    }
}

fn bytes(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1000.0 {
            return if unit == "B" || v >= 100.0 { format!("{v:.0} {unit}") } else { format!("{v:.1} {unit}") };
        }
        v /= 1024.0;
    }
    format!("{v:.1} TB")
}

fn duration(secs: u64) -> String {
    match secs {
        0..=59 => "不到 1 分钟".into(),
        60..=3599 => format!("{} 分钟", secs / 60),
        3600..=86399 => format!("{} 小时 {} 分钟", secs / 3600, secs % 3600 / 60),
        _ => format!("{} 天 {} 小时", secs / 86400, secs % 86400 / 3600),
    }
}

/// The kinds the activity page filters by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Up,
    Down,
    Deleted,
    Attention,
    Other,
}

/// One line of the activity list.
#[derive(Clone, PartialEq)]
struct Row {
    key: String,
    /// The local folder it is in.
    local: String,
    group: Group,
    verb: &'static str,
    path: String,
    detail: String,
    time: String,
    at: i64,
}

fn verb(kind: &EventKind) -> (&'static str, Group) {
    match kind {
        EventKind::Uploaded => ("已上传", Group::Up),
        EventKind::Downloaded => ("已下载", Group::Down),
        EventKind::DeletedLocal => ("已从本机删除", Group::Deleted),
        EventKind::DeletedRemote => ("已从服务器删除", Group::Deleted),
        EventKind::Conflict => ("有冲突，两份都已保留", Group::Attention),
        EventKind::Skipped => ("已跳过", Group::Other),
        EventKind::Synced => ("已同步", Group::Other),
        EventKind::Error => ("出错", Group::Attention),
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn clock(ms: i64) -> String {
    match (now_ms() - ms) / 1000 {
        i64::MIN..=4 => "刚刚".into(),
        ago @ 5..=59 => format!("{ago} 秒前"),
        ago @ 60..=3599 => format!("{} 分钟前", ago / 60),
        ago @ 3600..=86399 => format!("{} 小时前", ago / 3600),
        ago => format!("{} 天前", ago / 86400),
    }
}

/// Sets a signal only when the value changes, so unchanged ticks redraw
/// nothing.
fn put<T: Clone + PartialEq + 'static>(s: Signal<T>, v: T) {
    if s.get_untracked() != v {
        s.set(v);
    }
}

/// What the right side of the window shows.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Page {
    Overview,
    Activity,
    /// One synced folder, by its local path.
    Folder(String),
    Add,
    Settings,
}

/// The app's state and what the pages do to it. Its signals belong to the
/// app's root, as do the tasks its methods start: they run to their end
/// whatever page shows by then.
#[derive(Clone, Copy)]
struct Ctx {
    root: Owner,
    /// The settings in effect; the form fields below may differ.
    saved: Signal<Config>,
    configured: Signal<bool>,
    page: Signal<Page>,
    // Form fields.
    server: Signal<String>,
    token: Signal<String>,
    on_demand: Signal<bool>,
    /// The folder being added (or made at setup): local, server directory.
    local: Signal<String>,
    remote: Signal<String>,
    error: Signal<String>,
    busy: Signal<bool>,
    to_tray: Signal<bool>,
    autostart: Signal<bool>,
    /// Why the start at login could not be changed, shown next to it.
    autostart_error: Signal<String>,
    paused: Signal<bool>,
    // Status, refreshed from the sync services.
    total: Signal<Info>,
    infos: Signal<Vec<Info>>,
    rows: Signal<Vec<Row>>,
}

impl Ctx {
    fn new() -> Ctx {
        let saved = Config::load().unwrap_or_default();
        Ctx {
            root: Owner::current(),
            configured: signal(saved.complete()),
            page: signal(if preview::on() { preview::page() } else { Page::Overview }),
            server: signal(if saved.server.is_empty() { config::DEFAULT_SERVER.to_string() } else { saved.server.clone() }),
            token: signal(saved.token.clone()),
            on_demand: signal(saved.on_demand),
            local: signal(saved.folders.first().map(|f| f.local.clone()).unwrap_or_else(config::default_local)),
            remote: signal(saved.folders.first().map(|f| f.remote.clone()).unwrap_or_default()),
            error: signal(String::new()),
            busy: signal(false),
            to_tray: signal(saved.minimize_to_tray),
            autostart: signal(false),
            autostart_error: signal(String::new()),
            paused: signal(saved.paused),
            total: signal(Info { last: "还没有".into(), ..Info::default() }),
            infos: signal(Vec::new()),
            rows: signal(Vec::new()),
            saved: signal(saved),
        }
    }

    fn folders(&self) -> Vec<config::Folder> {
        self.saved.get().folders
    }

    /// The settings form differs from what is in effect.
    fn dirty(&self) -> bool {
        let c = self.saved.get();
        self.server.get().trim().trim_end_matches('/') != c.server
            || self.token.get().trim() != c.token
            || self.on_demand.get() != c.on_demand
    }

    /// Puts what is in effect back in the form.
    fn reset_form(&self) {
        let c = self.saved.get_untracked();
        put(self.server, c.server);
        put(self.token, c.token);
        put(self.on_demand, c.on_demand);
        put(self.error, String::new());
    }

    fn go(&self, page: Page) {
        if self.page.get_untracked() == page {
            return;
        }
        // Leaving a page drops what was typed there and not saved.
        self.reset_form();
        if page == Page::Add {
            self.local.set(String::new());
            self.remote.set(String::new());
        }
        self.page.set(page);
    }

    /// Reads the sync services' state into the signals.
    fn refresh(&self) {
        if !self.configured.get_untracked() {
            return;
        }
        let states = if preview::on() {
            preview::states(&self.saved.get_untracked().folders, self.paused.get_untracked())
        } else {
            states()
        };
        let many = states.len() > 1;
        let problems = PROBLEMS.lock().unwrap().clone();
        let mut total = Info::default();
        let mut infos = Vec::new();
        let mut rows = Vec::new();
        let mut last = None;
        total.status = if states.is_empty() { Status::Error } else { Status::Idle };
        for s in &states {
            let status = Status::of(&s.snap.phase);
            let problem = match &s.snap.phase {
                Phase::Error(m) | Phase::Offline(m) => m.clone(),
                _ => String::new(),
            };
            if status > total.status {
                total.status = status;
                total.problem = if many && !problem.is_empty() {
                    format!("{}：{problem}", folder_name(&s.local))
                } else {
                    problem.clone()
                };
            }
            total.files += s.snap.synced_files;
            last = last.max(s.snap.last_sync);
            let when = |t: Option<i64>| t.map(clock).unwrap_or_else(|| "还没有".into());
            infos.push(Info {
                local: s.local.clone(),
                status,
                problem,
                files: s.snap.synced_files,
                last: when(s.snap.last_sync),
                doing: s.snap.activity.as_ref().map(Doing::of),
            });
            rows.extend(s.snap.recent.iter().map(|e| {
                let (verb, group) = verb(&e.kind);
                Row {
                    key: format!("{}-{:?}-{}-{}", e.at, e.kind, s.local, e.path),
                    local: s.local.clone(),
                    group,
                    verb,
                    path: e.path.clone(),
                    detail: e.detail.clone(),
                    time: clock(e.at),
                    at: e.at,
                }
            }));
        }
        // Folders that did not start have no service to report it.
        for f in self.saved.get_untracked().folders {
            if !states.iter().any(|s| s.local == f.local) {
                infos.push(Info {
                    local: f.local,
                    status: Status::Error,
                    problem: "没有启动，到“概览”看原因".into(),
                    files: 0,
                    last: "还没有".into(),
                    doing: None,
                });
            }
        }
        // The one transferring, for the places with room for one.
        total.doing = infos.iter().filter_map(|i| i.doing.clone()).max_by_key(|d| !d.path.is_empty());
        if !problems.is_empty() {
            if states.len() < infos.len() {
                total.status = Status::Error;
            }
            total.problem = if total.problem.is_empty() { problems } else { format!("{}\n{problems}", total.problem) };
        }
        total.last = last.map(clock).unwrap_or_else(|| "还没有".into());
        rows.sort_by_key(|r| std::cmp::Reverse(r.at));
        put(self.total, total);
        put(self.infos, infos);
        put(self.rows, rows);
    }

    /// Changes and saves a setting that needs no restart of the sync.
    fn tweak(&self, change: impl FnOnce(&mut Config)) {
        let mut c = self.saved.get_untracked();
        change(&mut c);
        if let Err(e) = c.save() {
            self.error.set(format!("保存设置失败：{e}"));
        }
        self.saved.set(c);
    }

    fn toggle_pause(&self) {
        let p = !self.paused.get_untracked();
        self.paused.set(p);
        with_sync(|h| h.set_paused(p));
        self.tweak(|c| c.paused = p);
    }

    /// Syncs now; when no folder could start, tries to start them again.
    fn sync_now(&self) {
        if states().is_empty() && self.configured.get_untracked() {
            // What failed is in PROBLEMS, which the overview shows.
            let _ = start_sync(&self.saved.get_untracked());
        }
        with_sync(|h| h.sync_now());
    }

    fn toggle_tray(&self) {
        let v = !self.to_tray.get_untracked();
        self.to_tray.set(v);
        self.tweak(|c| c.minimize_to_tray = v);
    }

    fn toggle_autostart(&self) {
        let (this, want) = (*self, !self.autostart.get_untracked());
        this.autostart_error.set(String::new());
        if preview::on() && !preview::has("autostart") {
            return this.autostart.set(want);
        }
        self.root.run(|| {
            spawn(async move {
                let done = match set_launch_at_login(want).await {
                    Ok(()) if want => start_in_tray().map_err(|e| e.to_string()),
                    Ok(()) => Ok(()),
                    Err(e) => Err(e.to_string()),
                };
                // What Windows will do, whatever was asked.
                let on = launch_at_login().await;
                this.autostart.set(on);
                if let Err(e) = done {
                    this.autostart_error.set(format!("开机启动设置失败：{e}"));
                } else if want && !on {
                    this.autostart_error.set(
                        "Windows 里把 Tide 的开机启动关掉了。到“设置 → 应用 → 启动”里打开 Tide，再回来看。".into(),
                    );
                }
            })
        });
    }

    /// Checks `cfg` (also against the server), saves it, restarts the sync
    /// with it and shows `then`.
    fn commit(&self, mut cfg: Config, then: Page) {
        if self.busy.get_untracked() {
            return;
        }
        let fail = |e: &str| self.error.set(e.into());
        cfg.server = cfg.server.trim().trim_end_matches('/').to_string();
        cfg.token = cfg.token.trim().to_string();
        if !cfg.server.starts_with("http://") && !cfg.server.starts_with("https://") {
            return fail("服务器地址要以 https:// 开头");
        }
        if cfg.token.is_empty() {
            return fail("请填写访问令牌");
        }
        if !preview::on() && let Err(e) = config::check(&cfg.folders) {
            return fail(&e);
        }
        self.error.set(String::new());
        self.busy.set(true);
        let this = *self;
        let work = async move {
            let probe = cfg.clone();
            let checked = if preview::on() {
                Ok(())
            } else {
                blocking(move || {
                    Api::new(&probe.server, &probe.token).ping().map(|_| ()).map_err(|e| format!("连接失败：{e:#}"))
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            };
            this.busy.set(false);
            // These may have been switched while the server answered.
            let now = this.saved.get_untracked();
            cfg.minimize_to_tray = now.minimize_to_tray;
            cfg.paused = now.paused;
            if let Err(e) = checked.and_then(|()| cfg.save().map_err(|e| format!("保存设置失败：{e}"))) {
                return this.error.set(e);
            }
            this.saved.set(cfg.clone());
            this.reset_form();
            if let Err(e) = start_sync(&cfg) {
                return this.error.set(e);
            }
            this.configured.set(true);
            this.refresh();
            this.page.set(then);
        };
        self.root.run(|| spawn(work));
    }

    /// First run: connects and syncs the one folder of the form.
    fn connect(&self) {
        let local = self.local.get_untracked().trim().to_string();
        let remote = match config::clean_remote(&self.remote.get_untracked()) {
            Ok(r) => r,
            Err(e) => return self.error.set(e),
        };
        if let Err(e) = config::ensure_local(&local) {
            return self.error.set(e);
        }
        let cfg = Config {
            server: self.server.get_untracked(),
            token: self.token.get_untracked(),
            folders: vec![config::Folder { local, remote }],
            ..self.saved.get_untracked()
        };
        self.saved.update(|c| c.paused = false);
        self.paused.set(false);
        self.commit(cfg, Page::Overview);
    }

    fn save_settings(&self) {
        let cfg = Config {
            server: self.server.get_untracked(),
            token: self.token.get_untracked(),
            on_demand: self.on_demand.get_untracked(),
            ..self.saved.get_untracked()
        };
        self.commit(cfg, Page::Settings);
    }

    fn add_folder(&self) {
        let remote = match config::clean_remote(&self.remote.get_untracked()) {
            Ok(r) => r,
            Err(e) => return self.error.set(e),
        };
        let local = self.local.get_untracked().trim().to_string();
        if local.is_empty() {
            return self.error.set("请选择本机的文件夹".into());
        }
        let mut cfg = self.saved.get_untracked();
        if let Some(f) = cfg.folders.iter().find(|f| config::nested(&f.local, &local)) {
            return self.error.set(format!("{local} 和已在同步的 {} 互相包含", f.local));
        }
        if let Some(f) = cfg.folders.iter().find(|f| f.remote.to_lowercase() == remote.to_lowercase()) {
            return self.error.set(format!("{} 已经同步到 {} 了", server_side(&remote), f.local));
        }
        if let Err(e) = config::ensure_local(&local) {
            return self.error.set(e);
        }
        cfg.folders.push(config::Folder { local: local.clone(), remote });
        self.commit(cfg, Page::Folder(local));
    }

    fn remove_folder(&self, local: &str) {
        let mut cfg = self.saved.get_untracked();
        cfg.folders.retain(|f| f.local != local);
        self.commit(cfg, Page::Overview);
    }

    /// Unlinks this computer: stops syncing and forgets the token. With
    /// files on demand, Windows removes the placeholders (downloaded files
    /// stay); everything remains on the server.
    fn disconnect(&self) {
        if self.busy.get_untracked() {
            return;
        }
        stop_sync();
        cloud::stop();
        PROBLEMS.lock().unwrap().clear();
        self.tweak(|c| c.token.clear());
        self.reset_form();
        let main = self.saved.get_untracked().folders.into_iter().next();
        self.local.set(main.as_ref().map(|f| f.local.clone()).unwrap_or_default());
        self.remote.set(main.map(|f| f.remote).unwrap_or_default());
        self.configured.set(false);
        self.page.set(Page::Overview);
    }

    /// Asks for the local folder. One being added goes to a server
    /// directory of its name unless one was chosen.
    fn pick_local(&self) {
        let this = *self;
        self.root.run(|| {
            spawn(async move {
                if let Ok(Some(paths)) = pick_paths(OpenDialog::folders().title("选择本机的文件夹")).await
                    && let Some(p) = paths.first()
                {
                    let local = p.display().to_string();
                    if this.configured.get_untracked() && this.remote.get_untracked().trim().is_empty() {
                        this.remote.set(config::remote_for(&local, &this.saved.get_untracked().folders));
                    }
                    this.local.set(local);
                }
            })
        });
    }

    fn open_web(&self) {
        let s = self.saved.get_untracked().server;
        self.root.run(|| {
            spawn(async move {
                let _ = open_url(s).await;
            })
        });
    }
}

/// The argument of a start at login: no window, only the tray icon.
const IN_TRAY: &str = "--background";

/// Adds [`IN_TRAY`] to the login item, which nsh writes as the bare path
/// (and still takes for its own with an argument).
#[cfg(windows)]
fn start_in_tray() -> std::io::Result<()> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let (run, _) =
        RegKey::predef(HKEY_CURRENT_USER).create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
    // The name is the app's id, as in main.rs and the installer.
    run.set_value("com.stonejing.tide", &format!("\"{}\" {IN_TRAY}", std::env::current_exe()?.display()))
}

#[cfg(not(windows))]
fn start_in_tray() -> std::io::Result<()> {
    Ok(())
}

/// The file by which a second start asks the running Tide for its window.
fn show_request() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("tide").join("show")
}

pub fn ask_to_show() {
    // Windows' own start at login is no reason to show it.
    if !std::env::args().any(|a| a == IN_TRAY) {
        let _ = std::fs::write(show_request(), "");
    }
}

/// A server directory as shown: `服务器 /文档`.
fn server_side(remote: &str) -> String {
    if remote.is_empty() { "整个服务器".to_string() } else { format!("服务器 /{remote}") }
}

/// Started to look at the UI with made-up data (`preview`).
pub fn is_preview() -> bool {
    preview::on()
}

/// The app's colors (`assets/theme.json`), for the window's root.
pub fn tokens() -> Tokens {
    nsh_base::Theme::from_json(include_str!("../assets/theme.json")).unwrap_or_default().into_tokens()
}

/// The application's root: the window (opened and closed by `open`) and the
/// tray icon.
#[component]
pub fn App() -> impl IntoElement {
    let cx = Ctx::new();
    let open = signal(!std::env::args().any(|a| a == IN_TRAY));
    if preview::has("dark") {
        set_color_scheme(Appearance::Dark);
    } else if preview::has("light") {
        set_color_scheme(Appearance::Light);
    }
    spawn(async move { cx.autostart.set(launch_at_login().await) });

    // A folder that cannot start (its drive is missing, say) is reported on
    // the overview; the settings stay as they are.
    if cx.configured.get_untracked() {
        let _ = start_sync(&cx.saved.get_untracked());
    }
    cx.refresh();
    set_interval(Duration::from_millis(500), move || {
        cx.refresh();
        if !preview::on() && std::fs::remove_file(show_request()).is_ok() {
            open.set(true);
        }
    });

    // Closing the window keeps the app (and the sync) running in the tray.
    set_quit_mode(QuitMode::Explicit);
    if !preview::on() {
        set_tray(
            tray()
                .tooltip("Tide 同步盘")
                .on_click(move |_| open.set(true))
                .menu([
                    MenuItem::new("打开 Tide").on_select(move || open.set(true)),
                    MenuItem::new("立即同步").on_select(move || cx.sync_now()),
                    MenuItem::new("暂停 / 继续").on_select(move || cx.toggle_pause()),
                    MenuItem::separator(),
                    MenuItem::new("退出").on_select(|| {
                        stop_sync();
                        quit();
                    }),
                ]),
        );
    }

    let mut attrs = WindowAttributes::default();
    attrs.close_on_press = Some(false);
    attrs.min_size = Some(Some(size(px(760.0), px(520.0))));
    // The sidebar and the page reach the window's top edge; the system's
    // buttons stay in the page's corner.
    let mut bar = TitleBarOptions::default();
    bar.style = TitleBarStyle::Hidden;
    bar.height = Some(px(pages::BAR));
    attrs.title_bar = Some(bar);

    window()
        // Not the "main" of versions before 0.3, whose remembered size was
        // that of a narrow one-column window.
        .id("workspace")
        .title("Tide")
        .default_size(size(px(980.0), px(680.0)))
        .restore_bounds(!preview::on())
        .attributes(attrs)
        .open(move || open.get())
        .on_close_press(move |_| {
            open.set(false);
            if preview::on() {
                quit();
            }
        })
        .on_open_change(move |e| open.set(e.open))
        .content(move || {
            // Minimizing hides the window to the tray (its icon brings it back).
            current_window().on_mode_change(move |_, minimized| {
                if minimized && cx.to_tray.get_untracked() && !preview::on() {
                    open.set(false);
                }
            });
            pages::shell(cx)
        })
}

#[native_module("tide/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_worded() {
        let mut a = Activity {
            step: Step::Uploading,
            path: "a/b.mp4".into(),
            done: 1 << 30,
            size: 2 << 30,
            files_done: 20,
            files_total: 96,
            bytes_done: 3 << 30,
            bytes_total: 10 << 30,
            speed: 1 << 20,
        };
        let d = Doing::of(&a);
        assert_eq!(d.amount, "1.0 GB / 2.0 GB · 50% · 1.0 MB/s");
        assert_eq!(d.overall, "第 21 个，共 96 个 · 总共 3.0 GB / 10.0 GB · 约剩 1 小时 59 分钟");
        assert_eq!(d.count, "21/96");
        // Stalled: no guess at the time left.
        a.speed = 0;
        let d = Doing::of(&a);
        assert!(d.amount.ends_with("0 B/s") && !d.overall.contains("约剩"), "{d:?}", d = (d.amount, d.overall));
        assert_eq!(Doing::of(&Activity::default()).verb, "正在检查改动");
        assert_eq!((bytes(0), bytes(999), bytes(1023 << 10)), ("0 B".into(), "999 B".into(), "1.0 MB".into()));
    }
}
