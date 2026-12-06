//! Tide's desktop client: a window to connect a folder to a tide server and
//! watch it sync, and a tray icon that keeps syncing after the window
//! closes. The sync itself runs on `tide_sync`'s background threads; the UI
//! reads its snapshot twice a second.

mod config;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use nsh_base::theme;
use nsh_core::desktop::{QuitMode, WindowAttributes};
use nsh_core::element::desktop::{
    MenuItem, current_window, launch_at_login, quit, set_launch_at_login, set_quit_mode, set_tray, tray, window,
};
use nsh_core::element::input;
use nsh_core::file_dialog::OpenDialog;
use nsh_core::prelude::*;
use tide_sync::api::{Api, ServerDir};
use tide_sync::runner::{default_state_path, device_name};
use tide_proto::path_key;
use tide_sync::runner::Snapshot;
use tide_sync::{EventKind, Mapping, Phase, Settings, SyncHandle};

pub use config::Config;

/// One synced folder's running service. Their calls are thread-safe and cheap.
struct Running {
    /// The folder's name, prefixed to its activity when there are several.
    name: String,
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
fn start_sync(cfg: &Config) -> anyhow_like::Result<()> {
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
                running.push(Running { name: folder_name(&f.local), handle: h });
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

/// All folders' state as one: the most pressing phase, their files and
/// activity together.
fn snapshot() -> Option<Snapshot> {
    let running = SYNC.lock().unwrap();
    if running.is_empty() {
        return None;
    }
    let many = running.len() > 1;
    let rank = |p: &Phase| match p {
        Phase::Error(_) => 5,
        Phase::Offline(_) => 4,
        Phase::Syncing => 3,
        Phase::Starting => 2,
        Phase::Paused => 1,
        Phase::Idle => 0,
    };
    let mut all = Snapshot { phase: Phase::Idle, last_sync: None, synced_files: 0, recent: Default::default() };
    let mut events = Vec::new();
    for r in running.iter() {
        let s = r.handle.snapshot();
        if rank(&s.phase) > rank(&all.phase) {
            all.phase = match s.phase {
                Phase::Error(m) if many => Phase::Error(format!("{}：{m}", r.name)),
                Phase::Offline(m) if many => Phase::Offline(format!("{}：{m}", r.name)),
                p => p,
            };
        }
        all.synced_files += s.synced_files;
        all.last_sync = all.last_sync.max(s.last_sync);
        events.extend(s.recent.into_iter().map(|mut e| {
            if many {
                e.path = format!("{}/{}", r.name, e.path);
            }
            e
        }));
    }
    events.sort_by_key(|e| std::cmp::Reverse(e.at));
    events.truncate(50);
    all.recent = events.into();
    Some(all)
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

mod anyhow_like {
    pub type Result<T> = std::result::Result<T, String>;
}

/// One line of the activity list.
#[derive(Clone, PartialEq)]
struct Row {
    key: String,
    verb: &'static str,
    path: String,
    detail: String,
    time: String,
    bad: bool,
}

fn verb(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::Uploaded => "上传",
        EventKind::Downloaded => "下载",
        EventKind::DeletedLocal => "已删除（本机）",
        EventKind::DeletedRemote => "已删除（服务器）",
        EventKind::Conflict => "冲突",
        EventKind::Skipped => "跳过",
        EventKind::Synced => "已同步",
        EventKind::Error => "错误",
    }
}

fn clock(ms: i64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let ago = (now - ms) / 1000;
    match ago {
        i64::MIN..=4 => "刚刚".into(),
        5..=59 => format!("{ago} 秒前"),
        60..=3599 => format!("{} 分钟前", ago / 60),
        3600..=86399 => format!("{} 小时前", ago / 3600),
        _ => format!("{} 天前", ago / 86400),
    }
}

/// Sets a signal only when the value changes, so unchanged ticks redraw
/// nothing.
fn put<T: Clone + PartialEq + 'static>(s: Signal<T>, v: T) {
    if s.get_untracked() != v {
        s.set(v);
    }
}

/// The application's root: the window (opened and closed by `open`) and the
/// tray icon.
#[component]
pub fn App() -> impl IntoElement {
    let saved = Config::load().unwrap_or_default();
    let configured = signal(saved.complete());
    let open = signal(true);

    // Form fields.
    let server = signal(if saved.server.is_empty() { "https://".to_string() } else { saved.server.clone() });
    let token = signal(saved.token.clone());
    // The setup screen's folder; once set up, `folders` lists them all.
    let folder = signal(saved.folders.first().map(|f| f.local.clone()).unwrap_or_default());
    // With `folder`: the server directory, at setup and when adding a folder.
    let remote = signal(saved.folders.first().map(|f| f.remote.clone()).unwrap_or_default());
    let folders = signal(saved.folders.clone());
    // Settings: the add-a-folder panel is open.
    let adding = signal(false);
    let form_error = signal(String::new());
    let busy = signal(false);
    let on_demand = signal(saved.on_demand);
    let to_tray = signal(saved.minimize_to_tray);
    let autostart = signal(false);
    spawn(async move { autostart.set(launch_at_login().await) });
    // 0: status, 1: settings (once configured).
    let page = signal(0u8);

    // Status, refreshed from the sync service.
    let phase = signal(String::from("启动中"));
    let phase_tone = signal(0u8); // 0 neutral, 1 good, 2 busy, 3 bad
    let detail = signal(String::new());
    let files = signal(0u64);
    let last = signal(String::from("还没有"));
    let paused = signal(saved.paused);
    let rows = signal(Vec::<Row>::new());

    if saved.complete() {
        if let Err(e) = start_sync(&saved) {
            configured.set(false);
            form_error.set(e);
        }
    }

    set_interval(Duration::from_millis(500), move || {
        let Some(snap) = snapshot() else { return };
        let (label, tone, more) = match &snap.phase {
            Phase::Starting => ("启动中", 0, String::new()),
            Phase::Syncing => ("正在同步", 2, String::new()),
            Phase::Idle => ("已同步", 1, String::new()),
            Phase::Paused => ("已暂停", 0, String::new()),
            Phase::Offline(m) => ("连不上服务器", 3, m.clone()),
            Phase::Error(m) => ("同步出错", 3, m.clone()),
        };
        put(phase, label.to_string());
        put(phase_tone, tone);
        let more = if more.is_empty() { PROBLEMS.lock().unwrap().clone() } else { more };
        put(detail, more);
        put(files, snap.synced_files);
        put(last, snap.last_sync.map(clock).unwrap_or_else(|| "还没有".into()));
        let list: Vec<Row> = snap
            .recent
            .iter()
            .take(30)
            .map(|e| Row {
                key: format!("{}-{:?}-{}", e.at, e.kind, e.path),
                verb: verb(&e.kind),
                path: e.path.clone(),
                detail: e.detail.clone(),
                time: clock(e.at),
                bad: matches!(e.kind, EventKind::Error | EventKind::Conflict),
            })
            .collect();
        put(rows, list);
    });

    // Closing the window keeps the app (and the sync) running in the tray.
    set_quit_mode(QuitMode::Explicit);
    let toggle_pause = move || {
        let p = !paused.get_untracked();
        paused.set(p);
        with_sync(|h| h.set_paused(p));
        if let Some(mut c) = Config::load() {
            c.paused = p;
            let _ = c.save();
        }
    };
    set_tray(
        tray()
            .tooltip("Tide 同步盘")
            .on_click(move |_| open.set(true))
            .menu([
                MenuItem::new("打开 Tide").on_select(move || open.set(true)),
                MenuItem::new("立即同步").on_select(|| with_sync(|h| h.sync_now())),
                MenuItem::new("暂停 / 继续").on_select(toggle_pause),
                MenuItem::separator(),
                MenuItem::new("退出").on_select(|| {
                    stop_sync();
                    quit();
                }),
            ]),
    );

    // Connects (first run) or applies the settings page. Changing the
    // server, token, folder or on-demand mode checks the server and restarts
    // the sync; the rest is just saved.
    let apply = move || {
        if busy.get_untracked() {
            return;
        }
        let old = Config::load().unwrap_or_default();
        let first = !configured.get_untracked();
        let cfg = Config {
            server: server.get_untracked().trim().trim_end_matches('/').to_string(),
            token: token.get_untracked().trim().to_string(),
            folders: if first {
                let r = match config::clean_remote(&remote.get_untracked()) {
                    Ok(r) => r,
                    Err(e) => {
                        form_error.set(e);
                        return;
                    }
                };
                vec![config::Folder { local: folder.get_untracked().trim().to_string(), remote: r }]
            } else {
                folders.get_untracked()
            },
            paused: if first { false } else { old.paused },
            on_demand: on_demand.get_untracked(),
            minimize_to_tray: to_tray.get_untracked(),
            ..Config::default()
        };
        if !cfg.server.starts_with("http://") && !cfg.server.starts_with("https://") {
            form_error.set("服务器地址要以 https:// 开头".into());
            return;
        }
        if cfg.token.is_empty() {
            form_error.set("请填写访问令牌".into());
            return;
        }
        if first && let Err(e) = config::ensure_local(&cfg.folders[0].local) {
            form_error.set(e);
            return;
        }
        if let Err(e) = config::check(&cfg.folders) {
            form_error.set(e);
            return;
        }
        form_error.set(String::new());
        let restart = first
            || cfg.server != old.server
            || cfg.token != old.token
            || cfg.folders != old.folders
            || cfg.on_demand != old.on_demand;
        if !restart {
            if let Err(e) = cfg.save() {
                form_error.set(format!("保存设置失败：{e}"));
                return;
            }
            page.set(0);
            return;
        }
        busy.set(true);
        spawn(async move {
            let probe = cfg.clone();
            let checked = blocking(move || Api::new(&probe.server, &probe.token).ping().map_err(|e| format!("{e:#}")))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            busy.set(false);
            if let Err(e) = checked {
                form_error.set(format!("连接失败：{e}"));
                return;
            }
            if let Err(e) = cfg.save() {
                form_error.set(format!("保存设置失败：{e}"));
                return;
            }
            match start_sync(&cfg) {
                Ok(()) => {
                    folders.set(cfg.folders.clone());
                    paused.set(cfg.paused);
                    configured.set(true);
                    adding.set(false);
                    page.set(0);
                }
                Err(e) => form_error.set(e),
            }
        });
    };

    let toggle_autostart = move || {
        let want = !autostart.get_untracked();
        spawn(async move {
            match set_launch_at_login(want).await {
                Ok(()) => autostart.set(want),
                Err(e) => form_error.set(format!("开机启动设置失败：{e:?}")),
            }
        });
    };

    // Unlinks this computer: stops syncing and forgets the token. With files
    // on demand, Windows removes the placeholders (downloaded files stay);
    // everything remains on the server.
    let disconnect = move || {
        stop_sync();
        cloud::stop();
        if let Some(mut c) = Config::load() {
            c.token.clear();
            let _ = c.save();
        }
        token.set(String::new());
        let main = folders.get_untracked().first().cloned().unwrap_or(config::Folder { local: String::new(), remote: String::new() });
        folder.set(main.local);
        remote.set(main.remote);
        adding.set(false);
        form_error.set(String::new());
        page.set(0);
        configured.set(false);
    };

    // The local folder, at setup or when adding one. A folder added in the
    // settings goes to a server directory of its name unless one was chosen.
    let pick_folder = move || {
        spawn(async move {
            if let Ok(Some(paths)) = pick_paths(OpenDialog::folders().title("选择本机的文件夹")).await
                && let Some(p) = paths.first()
            {
                let local = p.display().to_string();
                if adding.get_untracked() && remote.get_untracked().trim().is_empty() {
                    remote.set(config::remote_for(&local, &folders.get_untracked()));
                }
                folder.set(local);
            }
        });
    };

    // Settings: opens the add-a-folder panel.
    let add_folder = move || {
        folder.set(String::new());
        remote.set(String::new());
        form_error.set(String::new());
        adding.set(true);
    };
    let confirm_add = move || {
        let r = match config::clean_remote(&remote.get_untracked()) {
            Ok(r) => r,
            Err(e) => {
                form_error.set(e);
                return;
            }
        };
        let local = folder.get_untracked().trim().to_string();
        if local.is_empty() {
            form_error.set("请选择下载到本机的位置".into());
            return;
        }
        let mut list = folders.get_untracked();
        if let Some(f) = list.iter().find(|f| config::nested(&f.local, &local)) {
            form_error.set(format!("{local} 和已在同步的 {} 互相包含", f.local));
            return;
        }
        if let Some(f) = list.iter().find(|f| f.remote.to_lowercase() == r.to_lowercase()) {
            let at = if r.is_empty() { "整个服务器".to_string() } else { format!("/{r}") };
            form_error.set(format!("服务器上的 {at} 已经同步到 {} 了", f.local));
            return;
        }
        if let Err(e) = config::ensure_local(&local) {
            form_error.set(e);
            return;
        }
        list.push(config::Folder { local, remote: r });
        folders.set(list);
        form_error.set(String::new());
        // Takes effect now, with the rest of the page. The panel stays open
        // until that is done: closing it would end the task `apply` starts
        // (a task belongs to the part of the view that spawned it).
        apply();
    };

    let mut attrs = WindowAttributes::default();
    attrs.close_on_press = Some(false);

    window()
        .id("main")
        .title("Tide")
        .default_size(size(px(460.0), px(620.0)))
        .restore_bounds(true)
        .attributes(attrs)
        .open(move || open.get())
        .on_close_press(move |_| open.set(false))
        .on_open_change(move |e| open.set(e.open))
        .content(move || {
            // Minimizing hides the window to the tray (its icon brings it back).
            current_window().on_mode_change(move |_, minimized| {
                if minimized && to_tray.get_untracked() {
                    open.set(false);
                }
            });
            view()
                .flex_1()
                .bg(move || theme().background)
                .text_color(move || theme().foreground)
                .child(
                    when(move || configured.get() && page.get() == 1, move || {
                        let fields = Fields { server, token, folders, folder, remote, adding, on_demand, to_tray, autostart, error: form_error, busy };
                        settings_screen(fields, apply, add_folder, confirm_add, pick_folder, toggle_autostart, disconnect, move || {
                            // Back without saving: show what is in effect.
                            let c = Config::load().unwrap_or_default();
                            server.set(c.server);
                            token.set(c.token);
                            folders.set(c.folders);
                            on_demand.set(c.on_demand);
                            to_tray.set(c.minimize_to_tray);
                            adding.set(false);
                            form_error.set(String::new());
                            page.set(0);
                        })
                    })
                    .otherwise(move || {
                        when(move || configured.get(), move || {
                            status_screen(phase, phase_tone, detail, files, last, paused, rows, folders, server, toggle_pause, move || {
                                page.set(1)
                            })
                        })
                        .otherwise(move || setup_screen(server, token, folder, remote, form_error, busy, apply, pick_folder))
                    }),
                )
        })
}

// ---- pieces ----

fn button(label: impl IntoReactive<SharedString>, primary: bool, on_press: impl Fn() + 'static) -> impl IntoElement {
    view()
        .px_4()
        .py_2()
        .rounded(px(8.0))
        .items_center()
        .cursor_pointer()
        .bg(move || if primary { theme().primary } else { theme().secondary })
        .hover(|s| s.opacity(0.9))
        .active(|s| s.opacity(0.7))
        .on_press(on_press)
        .child(
            text(label)
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || if primary { theme().primary_foreground } else { theme().secondary_foreground }),
        )
}

fn field(label: &'static str, input_el: impl IntoElement) -> impl IntoElement {
    view()
        .gap_1()
        .child(text(label).text_sm().text_color(move || theme().muted_foreground))
        .child(input_el)
}

fn text_input(value: Signal<String>, placeholder: &'static str, masked: bool) -> impl IntoElement {
    input()
        .value(move || value.get())
        .placeholder(placeholder)
        .masked(masked)
        .on_change(move |t: &str| value.set(t.to_string()))
        .px_3()
        .py_2()
        .rounded(px(8.0))
        .border_1()
        .border_color(move || theme().input)
        .bg(move || theme().card)
}

fn header(subtitle: impl IntoReactive<SharedString>) -> impl IntoElement {
    view()
        .gap_1()
        .child(text("Tide").text_size(px(20.0)).font_weight(FontWeight::BOLD))
        .child(text(subtitle).text_sm().text_color(move || theme().muted_foreground))
}

fn setup_screen(
    server: Signal<String>,
    token: Signal<String>,
    folder: Signal<String>,
    remote: Signal<String>,
    error: Signal<String>,
    busy: Signal<bool>,
    connect: impl Fn() + Copy + 'static,
    pick_folder: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    view()
        .flex_1()
        .p_6()
        .gap_4()
        .child(header("连接你的 Tide 服务器，选一个服务器上的文件夹同步到这台电脑"))
        .child(
            scroll().flex_1().child(
                view()
                    .gap_4()
                    .child(field("服务器地址", text_input(server, "https://drive.example.com", false)))
                    .child(field("访问令牌", text_input(token, "服务器 /etc/tide/token 里的内容", true)))
                    .child(folder_picker(server, token, remote, folder, error, pick_folder))
                    .child(when(move || !error.get().is_empty(), move || {
                        text(move || error.get()).text_sm().text_color(move || theme().destructive)
                    })),
            ),
        )
        .child(button(move || if busy.get() { SharedString::from("正在连接…") } else { SharedString::from("连接并开始同步") }, true, connect))
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

/// Picks a server directory (typed, or browsed on the server) and the local
/// folder it syncs with.
fn folder_picker(
    server: Signal<String>,
    token: Signal<String>,
    remote: Signal<String>,
    local: Signal<String>,
    error: Signal<String>,
    pick_local: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let browsing = signal(false);
    let dir = signal(String::new());
    let dirs = signal(Vec::<ServerDir>::new());
    let loading = signal(false);
    let load = move |d: String| {
        if loading.get_untracked() {
            return;
        }
        loading.set(true);
        let s = server.get_untracked().trim().trim_end_matches('/').to_string();
        let t = token.get_untracked().trim().to_string();
        spawn(async move {
            let got = blocking(move || Api::new(&s, &t).folders(&d).map(|v| (d, v)).map_err(|e| format!("{e:#}")))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            loading.set(false);
            match got {
                Ok((d, v)) => {
                    dir.set(d);
                    dirs.set(v);
                    browsing.set(true);
                    error.set(String::new());
                }
                Err(e) => error.set(format!("读不到服务器上的目录：{e}")),
            }
        });
    };
    let browser = move || {
        view()
            .gap_1()
            .p_2()
            .rounded(px(8.0))
            .border_1()
            .border_color(move || theme().border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        text(move || {
                            let d = dir.get();
                            if d.is_empty() { "/（整个服务器）".to_string() } else { format!("/{d}") }
                        })
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .flex_1(),
                    )
                    .child(when(move || !dir.get().is_empty(), move || {
                        button("上一级", false, move || {
                            let d = dir.get_untracked();
                            load(d.rsplit_once('/').map(|(up, _)| up.to_string()).unwrap_or_default());
                        })
                    }))
                    .child(button("选这个", true, move || {
                        remote.set(dir.get_untracked());
                        browsing.set(false);
                    })),
            )
            .child(when(move || dirs.get().is_empty(), || {
                text("这里没有子文件夹").text_xs().py_1().text_color(move || theme().muted_foreground)
            }))
            .child(each(
                move || dirs.get(),
                |d: &ServerDir| d.name.clone(),
                move |r, _| {
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.7))
                        .on_press(move || {
                            let d = dir.get_untracked();
                            let n = r.get_untracked().name;
                            load(if d.is_empty() { n } else { format!("{d}/{n}") });
                        })
                        .child(text(move || r.get().name).text_sm().truncate().flex_1())
                        .child(
                            text(move || {
                                let d = r.get();
                                format!("{} 个文件 · {}  ›", d.files, human_size(d.size))
                            })
                            .text_xs()
                            .flex_shrink_0()
                            .text_color(move || theme().muted_foreground),
                        )
                },
            ))
            .child(view().flex_row().justify_end().child(button("收起", false, move || browsing.set(false))))
    };
    // 0: a local folder goes up to the server; 1: a server folder comes down.
    let mode = signal(0u8);
    let tab = move |label: &'static str, i: u8| {
        view()
            .flex_1()
            .py_2()
            .items_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(move || if mode.get() == i { theme().card } else { theme().secondary })
            .on_press(move || {
                mode.set(i);
                browsing.set(false);
            })
            .child(
                text(label)
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || if mode.get() == i { theme().foreground } else { theme().muted_foreground }),
            )
    };
    let remote_field = move |label: &'static str| {
        field(
            label,
            view()
                .flex_row()
                .gap_2()
                .items_center()
                .child(view().flex_1().child(text_input(remote, "留空 = 整个服务器", false)))
                .child(button(
                    move || if loading.get() { SharedString::from("读取中…") } else { SharedString::from("浏览…") },
                    false,
                    move || load(config::clean_remote(&remote.get_untracked()).unwrap_or_default()),
                )),
        )
    };
    let local_field = move |label: &'static str| {
        field(
            label,
            view()
                .flex_row()
                .gap_2()
                .items_center()
                .child(view().flex_1().child(text_input(local, r"D:\Tide", false)))
                .child(button("选择…", false, pick_local)),
        )
    };
    let hint = move |t: &'static str| text(t).text_xs().text_color(move || theme().muted_foreground);
    view()
        .gap_3()
        .child(
            view()
                .flex_row()
                .gap_1()
                .p(px(3.0))
                .rounded(px(8.0))
                .bg(move || theme().secondary)
                .child(tab("同步本机的文件夹", 0))
                .child(tab("下载服务器上的文件夹", 1)),
        )
        .child(
            when(move || mode.get() == 0, move || {
                view()
                    .gap_3()
                    .child(local_field("本机的文件夹"))
                    .child(remote_field("放到服务器上的位置"))
                    .child(when(move || browsing.get(), browser))
                    .child(hint("这个文件夹里的文件会上传到服务器上的这个位置，之后两边自动同步。服务器位置默认用文件夹的名字。"))
            })
            .otherwise(move || {
                view()
                    .gap_3()
                    .child(remote_field("服务器上的文件夹"))
                    .child(when(move || browsing.get(), browser))
                    .child(local_field("下载到本机的位置"))
                    .child(hint("服务器上这个文件夹里的文件会同步到本机这个位置，之后两边自动同步。本机文件夹不存在会自动创建。"))
            }),
        )
}

fn status_screen(
    phase: Signal<String>,
    tone: Signal<u8>,
    detail: Signal<String>,
    files: Signal<u64>,
    last: Signal<String>,
    paused: Signal<bool>,
    rows: Signal<Vec<Row>>,
    folders: Signal<Vec<config::Folder>>,
    server: Signal<String>,
    toggle_pause: impl Fn() + Copy + 'static,
    settings: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let dot = view().w(px(10.0)).h(px(10.0)).rounded(px(5.0)).bg(move || match tone.get() {
        1 => rgb(0x16a34a).into(),
        2 => rgb(0x2563eb).into(),
        3 => theme().destructive,
        _ => theme().muted_foreground,
    });
    let host = move || {
        let s = server.get();
        let s = s.split_once("://").map(|(_, h)| h.to_string()).unwrap_or(s);
        s.trim_end_matches('/').to_string()
    };
    view()
        .flex_1()
        .p_5()
        .gap_4()
        // Top bar: what this is connected to, and the way to the rest.
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .gap(px(2.0))
                        .child(text("Tide 同步盘").text_base().font_weight(FontWeight::BOLD))
                        .child(text(host).text_xs().truncate().text_color(move || theme().muted_foreground)),
                )
                .child(button("网页版", false, move || {
                    let s = server.get_untracked();
                    spawn(async move {
                        let _ = open_url(s).await;
                    });
                }))
                .child(button("设置", false, settings)),
        )
        // Status.
        .child(
            card()
                .py_4()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(dot)
                        .child(text(move || phase.get()).text_lg().font_weight(FontWeight::SEMIBOLD).flex_1())
                        .child(button(move || if paused.get() { SharedString::from("继续") } else { SharedString::from("暂停") }, false, toggle_pause))
                        .child(button("立即同步", true, || with_sync(|h| h.sync_now()))),
                )
                .child(when(move || !detail.get().is_empty(), move || {
                    text(move || detail.get()).text_sm().number_of_lines(3).text_color(move || theme().destructive)
                }))
                .child(
                    text(move || format!("{} 个文件 · 上次同步 {}", files.get(), last.get()))
                        .text_sm()
                        .text_color(move || theme().muted_foreground),
                ),
        )
        // The folders, each opened from its row.
        .child(section("同步的文件夹"))
        .child(card().py_2().gap_1().child(each(
            move || folders.get(),
            |fo: &config::Folder| fo.local.to_lowercase(),
            move |r, _| {
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        view()
                            .flex_1()
                            .gap(px(2.0))
                            .child(text(move || folder_name(&r.get().local)).text_sm().font_weight(FontWeight::MEDIUM).truncate())
                            .child(
                                text(move || {
                                    let fo = r.get();
                                    let at = if fo.remote.is_empty() { "整个服务器".to_string() } else { format!("服务器 /{}", fo.remote) };
                                    // The server side first: a long local path is the part cut off.
                                    format!("{at} ⇄ {}", fo.local)
                                })
                                .text_xs()
                                .truncate()
                                .text_color(move || theme().muted_foreground),
                            ),
                    )
                    .child(button("打开", false, move || open_folder(r.get_untracked().local)))
            },
        )))
        // Activity.
        .child(section("最近活动"))
        .child(
            scroll().flex_1().child(
                view()
                    .gap_1()
                    .child(when(move || rows.get().is_empty(), || {
                        text("还没有活动。往文件夹里放点东西试试。").text_sm().text_color(move || theme().muted_foreground)
                    }))
                    .child(each(
                        move || rows.get(),
                        |r: &Row| r.key.clone(),
                        move |r, _| {
                            view()
                                .flex_row()
                                .gap_2()
                                .py_1()
                                .items_center()
                                .child(
                                    text(move || r.get().verb)
                                        .text_xs()
                                        .w(px(84.0))
                                        .flex_shrink_0()
                                        .text_color(move || if r.get().bad { theme().destructive } else { theme().muted_foreground }),
                                )
                                .child(
                                    text(move || {
                                        let r = r.get();
                                        if r.detail.is_empty() { r.path } else { format!("{} → {}", r.path, r.detail) }
                                    })
                                    .text_sm()
                                    .truncate()
                                    .flex_1(),
                                )
                                .child(text(move || r.get().time).text_xs().flex_shrink_0().text_color(move || theme().muted_foreground))
                        },
                    )),
            ),
        )
}

/// The settings page's fields.
#[derive(Clone, Copy)]
struct Fields {
    server: Signal<String>,
    token: Signal<String>,
    folders: Signal<Vec<config::Folder>>,
    /// The add-a-folder panel: its local folder and server directory.
    folder: Signal<String>,
    remote: Signal<String>,
    adding: Signal<bool>,
    on_demand: Signal<bool>,
    to_tray: Signal<bool>,
    autostart: Signal<bool>,
    error: Signal<String>,
    busy: Signal<bool>,
}

fn section(title: &'static str) -> impl IntoElement {
    text(title).text_xs().font_weight(FontWeight::SEMIBOLD).text_color(move || theme().muted_foreground)
}

fn card() -> View {
    view()
        .px_4()
        .py_2()
        .rounded(px(12.0))
        .border_1()
        .border_color(move || theme().border)
        .bg(move || theme().card)
}

/// A labelled on/off switch; pressing anywhere on the row toggles it.
fn switch_row(label: &'static str, hint: &'static str, value: Signal<bool>, on_toggle: impl Fn() + 'static) -> impl IntoElement {
    let track = move |on: bool| {
        view()
            .w(px(36.0))
            .h(px(20.0))
            .flex_shrink_0()
            .rounded(px(10.0))
            .p(px(2.0))
            .flex_row()
            .justify_start()
            .bg(move || if on { theme().primary } else { theme().muted_foreground.opacity(0.45) })
            .child(view().when(on, |v| v.flex_1()))
            .child(view().w(px(16.0)).h(px(16.0)).rounded(px(8.0)).bg(rgb(0xffffff)))
    };
    view()
        .flex_row()
        .items_center()
        .gap_3()
        .py_2()
        .cursor_pointer()
        .on_press(on_toggle)
        .child(
            view()
                .flex_1()
                .gap_1()
                .child(text(label).text_sm().font_weight(FontWeight::MEDIUM))
                .child(text(hint).text_xs().text_color(move || theme().muted_foreground)),
        )
        .child(when(move || value.get(), move || track(true)).otherwise(move || track(false)))
}

fn settings_screen(
    f: Fields,
    save: impl Fn() + Copy + 'static,
    add_folder: impl Fn() + Copy + 'static,
    confirm_add: impl Fn() + Copy + 'static,
    pick_folder: impl Fn() + Copy + 'static,
    toggle_autostart: impl Fn() + Copy + 'static,
    disconnect: impl Fn() + Copy + 'static,
    back: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    view()
        .flex_1()
        .p_6()
        .gap_4()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(text("设置").text_size(px(22.0)).font_weight(FontWeight::BOLD))
                .child(button("返回", false, back)),
        )
        .child(
            scroll().flex_1().child(
                view()
                    .gap_3()
                    .child(section("服务器"))
                    .child(
                        card()
                            .py_4()
                            .gap_3()
                            .child(field("服务器地址", text_input(f.server, "https://drive.example.com", false)))
                            .child(field("访问令牌", text_input(f.token, "服务器 /etc/tide/token 里的内容", true)))
                    )
                    .child(section("同步的文件夹"))
                    .child(
                        card()
                            .py_3()
                            .gap_3()
                            .child(each(
                                move || f.folders.get(),
                                |fo: &config::Folder| fo.local.to_lowercase(),
                                move |r, _| {
                                    let where_ = move || {
                                        let fo = r.get();
                                        let mut line = if fo.remote.is_empty() {
                                            "整个服务器（其他文件夹的目录除外）".to_string()
                                        } else {
                                            format!("服务器上的 /{}", fo.remote)
                                        };
                                        if let Some(other) = cloud::foreign(std::path::Path::new(&fo.local)) {
                                            line.push_str(&format!(" · 在 {other} 里：完整同步，不按需下载"));
                                        }
                                        line
                                    };
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_1()
                                                .gap_1()
                                                .child(text(move || r.get().local).text_sm().font_weight(FontWeight::MEDIUM).truncate())
                                                .child(text(where_).text_xs().number_of_lines(2).text_color(move || theme().muted_foreground)),
                                        )
                                        .child(when(move || f.folders.get().len() > 1, move || {
                                            button("移除", false, move || {
                                                let gone = r.get_untracked().local;
                                                let list: Vec<_> = f.folders.get_untracked().into_iter().filter(|x| x.local != gone).collect();
                                                f.folders.set(list);
                                            })
                                        }))
                                },
                            ))
                            .child(
                                when(move || f.adding.get(), move || {
                                    view()
                                        .gap_3()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(move || theme().border)
                                        .child(text("添加文件夹").text_sm().font_weight(FontWeight::SEMIBOLD))
                                        .child(folder_picker(f.server, f.token, f.remote, f.folder, f.error, pick_folder))
                                        .child(
                                            view()
                                                .flex_row()
                                                .gap_2()
                                                .justify_end()
                                                .child(button("取消", false, move || f.adding.set(false)))
                                                .child(button("添加", true, confirm_add)),
                                        )
                                })
                                .otherwise(move || view().flex_row().child(button("添加文件夹…", false, add_folder))),
                            )
                            .child(
                                text("每个本机文件夹对应服务器上的一个文件夹。添加后立即开始同步；移除要点下面的“保存”生效。OneDrive 里的文件夹也可以添加（完整同步）。移除后不再同步：已下载的文件留在原处，没下载的占位符会去掉，服务器上的文件不受影响。")
                                    .text_xs()
                                    .text_color(move || theme().muted_foreground),
                            ),
                    )
                    .child(section("同步"))
                    .child(card().child(switch_row(
                        "按需下载文件",
                        "文件先以占位符出现，打开时才下载；在资源管理器里右键可选“始终保留在此设备上”或“释放空间”",
                        f.on_demand,
                        move || f.on_demand.set(!f.on_demand.get_untracked()),
                    )))
                    .child(section("窗口"))
                    .child(
                        card()
                            .child(switch_row(
                                "最小化到系统托盘",
                                "最小化时隐藏窗口，点托盘图标再打开；关闭窗口同样留在托盘里继续同步",
                                f.to_tray,
                                move || f.to_tray.set(!f.to_tray.get_untracked()),
                            ))
                            .child(switch_row("开机自动启动", "登录 Windows 后在托盘里开始同步（立即生效）", f.autostart, toggle_autostart)),
                    )
                    .child(when(move || !f.error.get().is_empty(), move || {
                        text(move || f.error.get()).text_sm().text_color(move || theme().destructive)
                    }))
                    .child(section("断开"))
                    .child(
                        card()
                            .py_3()
                            .gap_2()
                            .child(
                                text("停止同步并忘记令牌。服务器上的文件不受影响；按需下载的占位符会从本机移除，已下载的文件保留。")
                                    .text_xs()
                                    .text_color(move || theme().muted_foreground),
                            )
                            .child(
                                view().flex_row().child(
                                    view()
                                        .px_4()
                                        .py_2()
                                        .rounded(px(8.0))
                                        .cursor_pointer()
                                        .border_1()
                                        .border_color(move || theme().destructive)
                                        .hover(|s| s.opacity(0.85))
                                        .on_press(disconnect)
                                        .child(
                                            text("断开此电脑")
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(move || theme().destructive),
                                        ),
                                ),
                            ),
                    ),
            ),
        )
        .child(button(
            move || if f.busy.get() { SharedString::from("正在连接…") } else { SharedString::from("保存") },
            true,
            save,
        ))
}

#[native_module("tide/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}
