//! Looking at the UI without syncing anything: a debug build started with
//! `TIDE_PREVIEW` set shows made-up data. It reads and writes no settings,
//! talks to no server and leaves Windows' sync roots alone, so it is safe on
//! a PC where Tide is in use. (Running with another `%APPDATA%` is not: at
//! start Tide unregisters the sync roots its settings do not name.)
//!
//! `TIDE_PREVIEW` is a page (`overview`, `activity`, `folder`, `add`,
//! `settings`, `setup`) and any of `dark`, `light`, `syncing`, `paused`,
//! `offline`, `empty`, separated by commas. With `autostart` the switch for
//! starting at login is the real one, for this exe.

use tide_sync::{Activity, Event, EventKind, Phase, Snapshot, Step};

use crate::config::{Config, Folder};
use crate::{FolderState, Page, now_ms};

fn words() -> Option<String> {
    if cfg!(debug_assertions) { std::env::var("TIDE_PREVIEW").ok().filter(|v| !v.is_empty()) } else { None }
}

pub fn on() -> bool {
    words().is_some()
}

pub fn has(word: &str) -> bool {
    words().is_some_and(|w| w.split(',').any(|x| x.trim() == word))
}

pub fn config() -> Option<Config> {
    if has("setup") {
        return None;
    }
    let folder = |local: &str, remote: &str| Folder { local: local.into(), remote: remote.into() };
    Some(Config {
        server: "https://drive.example.com".into(),
        token: "preview".into(),
        folders: vec![
            folder(r"D:\Tide", ""),
            folder(r"D:\Documents\工作笔记", "工作笔记"),
            folder(r"E:\Photos\2026 旅行照片", "照片/2026"),
        ],
        paused: has("paused"),
        ..Config::default()
    })
}

pub fn page() -> Page {
    match () {
        _ if has("activity") => Page::Activity,
        _ if has("add") => Page::Add,
        _ if has("settings") => Page::Settings,
        _ if has("folder") => Page::Folder(r"D:\Documents\工作笔记".into()),
        _ => Page::Overview,
    }
}

pub fn states(folders: &[Folder], paused: bool) -> Vec<FolderState> {
    let now = now_ms();
    let ev = |kind, path: &str, detail: &str, secs: i64| Event {
        kind,
        path: path.into(),
        detail: detail.into(),
        at: now - secs * 1000,
    };
    let recent = [
        vec![
            ev(EventKind::Uploaded, "项目/tide/设计稿 v3.fig", "", 12),
            ev(EventKind::Downloaded, "项目/预算 2027.xlsx", "", 340),
            ev(EventKind::DeletedRemote, "临时/截图 1.png", "", 4000),
            ev(EventKind::Synced, "README.md", "", 90000),
        ],
        vec![
            ev(EventKind::Conflict, "周报/第 50 周.md", "第 50 周 (conflict DESKTOP 2026-12-18).md", 95),
            ev(EventKind::Uploaded, "会议/产品评审.md", "", 1500),
            ev(EventKind::Downloaded, "阅读/很长很长的文件名用来检查截断效果是不是正常工作而不会把右边的时间挤出去.pdf", "", 8000),
        ],
        vec![
            ev(EventKind::Error, "京都/IMG_2041.HEIC", "文件正被另一个程序占用", 600),
            ev(EventKind::Downloaded, "京都/IMG_2040.HEIC", "", 640),
            ev(EventKind::DeletedLocal, "大阪/IMG_1200.HEIC", "", 86400 * 3),
        ],
    ];
    folders
        .iter()
        .enumerate()
        .map(|(i, f)| FolderState {
            local: f.local.clone(),
            snap: Snapshot {
                phase: match () {
                    _ if paused => Phase::Paused,
                    _ if has("offline") => Phase::Offline("error sending request: connection refused".into()),
                    _ if has("syncing") && i == 1 => Phase::Syncing,
                    _ => Phase::Idle,
                },
                last_sync: Some(now - 8000),
                activity: (has("syncing") && !paused && i == 1).then(|| Activity {
                    step: if has("reading") { Step::Reading } else { Step::Uploading },
                    path: "Inception (2010) [1080p]/Inception.2010.1080p.BrRip.x264.YIFY.mp4".into(),
                    done: 1_254_000_000 + (now as u64 / 1000 % 100) * 2_000_000,
                    size: 1_991_346_871,
                    files_done: 20,
                    files_total: 96,
                    bytes_done: 2_650_000_000,
                    bytes_total: 34_700_000_000,
                    speed: 1_830_000,
                }),
                synced_files: [1284, 326, 5127].get(i).copied().unwrap_or(0),
                recent: if has("empty") { Default::default() } else { recent.get(i).cloned().unwrap_or_default().into() },
            },
        })
        .collect()
}
