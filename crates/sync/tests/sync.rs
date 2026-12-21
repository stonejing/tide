//! End to end: a real server in this process, two clients with their own
//! folders, and the cases a sync drive must get right.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use tide_sync::api::Api;
use tide_sync::state::StateDb;
use tide_sync::{Engine, Event, EventKind, PassStats};

const TOKEN: &str = "test-token-0123456789";

struct Server {
    url: String,
    data: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

fn server() -> Server {
    let data = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let s = tide_server::Server::open(data.path(), TOKEN.into()).unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    rt.spawn(async move { axum::serve(listener, tide_server::router(s)).await.unwrap() });
    Server { url, data, _rt: rt }
}

impl Server {
    fn chunk_count(&self) -> usize {
        let root = self.data.path().join("chunks");
        walk(&root).into_iter().filter(|p| !p.strip_prefix(&root).unwrap().starts_with("tmp")).count()
    }
}

struct Client {
    dir: tempfile::TempDir,
    engine: Engine,
    events: Arc<std::sync::Mutex<Vec<Event>>>,
}

fn client(server: &Server, name: &str) -> Client {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let folder = dir.path().join("folder");
    fs::create_dir_all(&folder).unwrap();
    let mut state = StateDb::open(&state_dir.join("s.db")).unwrap();
    state.bind(&server.url, &folder.to_string_lossy()).unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = {
        let events = events.clone();
        Arc::new(move |e: &Event| events.lock().unwrap().push(e.clone()))
    };
    let mut engine = Engine::new(folder, Api::new(&server.url, TOKEN), state, name.into(), sink);
    engine.set_use_trash(false);
    Client { dir, engine, events }
}

/// Writes are dated in the past: the engine leaves files younger than two
/// seconds for a later pass. Each write gets a distinct mtime.
static CLOCK: AtomicI64 = AtomicI64::new(0);

impl Client {
    fn folder(&self) -> PathBuf {
        self.dir.path().join("folder")
    }

    fn write(&self, rel: &str, data: &[u8]) {
        let p = self.folder().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let t = filetime::FileTime::from_unix_time(now - 60 + CLOCK.fetch_add(1, Ordering::Relaxed), 0);
        filetime::set_file_mtime(&p, t).unwrap();
    }

    fn read(&self, rel: &str) -> Option<Vec<u8>> {
        fs::read(self.folder().join(rel)).ok()
    }

    fn rm(&self, rel: &str) {
        fs::remove_file(self.folder().join(rel)).unwrap();
    }

    fn sync(&mut self) -> PassStats {
        self.engine.pass().unwrap()
    }

    /// Relative paths of every file, sorted.
    fn files(&self) -> Vec<String> {
        let root = self.folder();
        let mut v: Vec<String> = walk(&root)
            .into_iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        v.sort();
        v
    }

    fn conflicts(&self) -> Vec<String> {
        self.files().into_iter().filter(|f| f.contains("(conflict ")).collect()
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2654435761) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
fn files_reach_the_other_client() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    let big = noise(6_000_000, 1);
    a.write("hello.txt", b"hello");
    a.write("empty", b"");
    a.write("docs/deep/nested/notes.md", "中文 内容".as_bytes());
    a.write("big.bin", &big);

    let up = a.sync();
    assert_eq!(up.uploaded, 4);
    let down = b.sync();
    assert_eq!(down.downloaded, 4);
    assert_eq!(a.files(), b.files());
    assert_eq!(b.read("big.bin").unwrap(), big);
    assert_eq!(b.read("docs/deep/nested/notes.md").unwrap(), "中文 内容".as_bytes());
    assert_eq!(b.read("empty").unwrap(), b"");

    // Quiet passes change nothing.
    let again = (a.sync(), b.sync());
    assert_eq!((again.0.uploaded, again.0.downloaded), (0, 0));
    assert_eq!((again.1.uploaded, again.1.downloaded), (0, 0));
}

#[test]
fn edits_upload_only_changed_chunks() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    let mut big = noise(12_000_000, 2);
    a.write("big.bin", &big);
    a.sync();
    b.sync();
    let before = s.chunk_count();
    assert!(before >= 5, "expected several chunks, got {before}");

    // Change 100 bytes in the middle.
    big[6_000_000..6_000_100].copy_from_slice(&[0xAB; 100]);
    a.write("big.bin", &big);
    a.sync();
    let added = s.chunk_count() - before;
    assert!(added <= 2, "an edit of 100 bytes added {added} chunks");

    b.sync();
    assert_eq!(b.read("big.bin").unwrap(), big);
}

#[test]
fn deletions_propagate() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    a.write("keep.txt", b"keep");
    a.write("dir/gone.txt", b"gone");
    a.sync();
    b.sync();

    b.rm("dir/gone.txt");
    assert_eq!(b.sync().deleted, 1);
    assert_eq!(a.sync().deleted, 1);
    assert_eq!(a.files(), vec!["keep.txt"]);
    // The emptied directory goes too.
    assert!(!a.folder().join("dir").exists());
}

#[test]
fn concurrent_edits_keep_both_versions() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    a.write("plan.txt", b"v1");
    a.sync();
    b.sync();

    a.write("plan.txt", b"edit from A");
    b.write("plan.txt", b"edit from B");
    a.sync();
    let stats = b.sync();
    assert_eq!(stats.conflicts, 1);

    // B: the server's (A's) version under the name, its own as a copy.
    assert_eq!(b.read("plan.txt").unwrap(), b"edit from A");
    let copies = b.conflicts();
    assert_eq!(copies.len(), 1, "{:?}", b.files());
    assert!(copies[0].starts_with("plan (conflict B "), "{copies:?}");
    assert_eq!(b.read(&copies[0]).unwrap(), b"edit from B");
    let ev = b.events.lock().unwrap();
    assert!(ev.iter().any(|e| e.kind == EventKind::Conflict && e.path == "plan.txt"));
    drop(ev);

    // A gets the copy too; both folders end up the same.
    a.sync();
    assert_eq!(a.files(), b.files());
    assert_eq!(a.read(&copies[0]).unwrap(), b"edit from B");
}

#[test]
fn an_edit_beats_a_deletion() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    a.write("doc.txt", b"v1");
    a.sync();
    b.sync();

    a.rm("doc.txt");
    b.write("doc.txt", b"v2 from B");
    a.sync(); // deletes on the server
    b.sync(); // B's edit conflicts with the deletion, and is kept
    assert_eq!(b.read("doc.txt").unwrap(), b"v2 from B");
    a.sync();
    assert_eq!(a.read("doc.txt").unwrap(), b"v2 from B");
    assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
}

#[test]
fn same_new_file_on_both_sides_is_not_a_conflict() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    a.write("same.txt", b"identical");
    b.write("same.txt", b"identical");
    a.sync();
    b.sync();
    a.sync();
    assert!(b.conflicts().is_empty(), "{:?}", b.files());
    assert_eq!(a.files(), vec!["same.txt"]);
    assert_eq!(b.files(), vec!["same.txt"]);
}

#[test]
fn an_emptied_folder_does_not_wipe_the_server() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    for i in 0..12 {
        a.write(&format!("f{i:02}.txt"), b"x");
    }
    a.sync();
    for i in 0..12 {
        a.rm(&format!("f{i:02}.txt"));
    }
    let err = a.engine.pass().unwrap_err();
    assert!(format!("{err:#}").contains("empty"), "{err:#}");
    b.sync();
    assert_eq!(b.files().len(), 12);
}

#[test]
fn a_bad_token_is_refused() {
    let s = server();
    let api = Api::new(&s.url, "wrong-token-wrong-token");
    let err = api.ping().unwrap_err();
    assert!(format!("{err:#}").contains("token"), "{err:#}");
    assert!(!tide_sync::api::is_offline(&err));
}

#[test]
fn temporary_and_lock_files_are_ignored() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));
    a.write("real.docx", b"doc");
    a.write("~$real.docx", b"lock");
    a.write("download.crdownload", b"partial");
    a.sync();
    b.sync();
    assert_eq!(b.files(), vec!["real.docx"]);
}

#[test]
fn folders_map_to_server_directories() {
    let s = server();
    // `all` sees the whole server; `docs` is a second local folder mapped to
    // /文档; `root` is the main folder, which leaves /文档 to `docs`.
    let (mut all, mut docs, mut root) = (client(&s, "all"), client(&s, "docs"), client(&s, "root"));
    docs.engine.set_mapping(tide_sync::Mapping::new("文档", []));

    // Before `docs` existed, `root` synced /文档 itself.
    root.write("文档/old.txt", b"old");
    root.write("top.txt", b"top");
    root.sync();
    root.engine.set_mapping(tide_sync::Mapping::new("", ["文档".to_string()]));

    docs.write("a.txt", b"from docs");
    docs.write("Sub/b.txt", b"nested");
    docs.sync();
    all.sync();
    assert_eq!(all.read("文档/a.txt").as_deref(), Some(&b"from docs"[..]));
    assert_eq!(all.read("文档/Sub/b.txt").as_deref(), Some(&b"nested"[..]));
    assert_eq!(docs.read("old.txt").as_deref(), Some(&b"old"[..]), "docs gets what was there");
    assert!(docs.read("top.txt").is_none(), "docs sees only /文档");

    // `root` neither downloads /文档 nor deletes it on the server.
    root.sync();
    assert!(root.read("文档/a.txt").is_none());
    all.sync();
    assert_eq!(all.read("文档/old.txt").as_deref(), Some(&b"old"[..]));

    // Changes flow both ways through the mapping.
    all.write("文档/c.txt", b"from all");
    all.sync();
    docs.sync();
    assert_eq!(docs.read("c.txt").as_deref(), Some(&b"from all"[..]));
    docs.rm("a.txt");
    docs.sync();
    all.sync();
    assert!(all.read("文档/a.txt").is_none());
    assert_eq!(all.read("top.txt").as_deref(), Some(&b"top"[..]));

    // `docs` removed from this computer: `root` takes /文档 back, all of it.
    root.engine.set_mapping(tide_sync::Mapping::new("", []));
    root.sync();
    assert_eq!(root.read("文档/c.txt").as_deref(), Some(&b"from all"[..]));
    assert_eq!(root.read("文档/Sub/b.txt").as_deref(), Some(&b"nested"[..]));
    assert_eq!(root.read("文档/old.txt").as_deref(), Some(&b"old"[..]));
}

/// The status page's last sync and recent activity outlive a restart (and
/// so a reinstall): they are kept next to the state database.
#[test]
fn history_survives_a_restart() {
    use tide_sync::runner::{Phase, Settings, SyncHandle};
    let srv = server();
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    fs::create_dir_all(&folder).unwrap();
    let f = folder.join("a.txt");
    fs::write(&f, b"hello").unwrap();
    let old = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    filetime::set_file_mtime(&f, old).unwrap();
    let settings = Settings {
        server: srv.url.clone(),
        token: TOKEN.into(),
        folder: folder.clone(),
        state_path: dir.path().join("state").join("s.db"),
        device: "a".into(),
        mapping: Default::default(),
    };
    let wait_idle = |h: &SyncHandle| {
        for _ in 0..100 {
            if h.snapshot().phase == Phase::Idle {
                return h.snapshot();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("no pass finished: {:?}", h.snapshot().phase);
    };
    let h = SyncHandle::start(settings.clone(), None).unwrap();
    let first = wait_idle(&h);
    h.stop();
    assert!(first.last_sync.is_some());
    assert!(first.recent.iter().any(|e| e.kind == EventKind::Uploaded && e.path == "a.txt"));

    let h = SyncHandle::start(settings.clone(), None).unwrap();
    let again = h.snapshot();
    h.stop();
    assert!(again.last_sync >= first.last_sync);
    assert!(again.recent.iter().any(|e| e.kind == EventKind::Uploaded && e.path == "a.txt"));

    // A client from before the history was saved: rebuilt from its files.
    fs::remove_file(tide_sync::runner::saved_path(&settings.state_path)).unwrap();
    let h = SyncHandle::start(settings, None).unwrap();
    let rebuilt = h.snapshot();
    h.stop();
    assert!(rebuilt.recent.iter().any(|e| e.kind == EventKind::Synced && e.path == "a.txt"));
}

/// While a pass runs, the snapshot tells which file it is at, how far it
/// is and how many files are synced; pausing and stopping do not wait for
/// the pass to end.
#[test]
fn a_running_pass_is_shown_and_can_be_paused() {
    use std::time::{Duration, Instant};
    use tide_sync::runner::{Phase, Settings, SyncHandle};
    use tide_sync::{Activity, Step};
    let srv = server();
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    fs::create_dir_all(&folder).unwrap();
    let old = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    const BIG: usize = 96 * 1024 * 1024;
    let mut x = 1u32;
    let noise: Vec<u8> = (0..BIG)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    for (name, data) in [("a.txt", &b"hello"[..]), ("b.bin", &noise), ("c.bin", &noise[1..])] {
        fs::write(folder.join(name), data).unwrap();
        filetime::set_file_mtime(folder.join(name), old).unwrap();
    }
    let total = (5 + BIG + BIG - 1) as u64;
    let h = SyncHandle::start(
        Settings {
            server: srv.url.clone(),
            token: TOKEN.into(),
            folder: folder.clone(),
            state_path: dir.path().join("state").join("s.db"),
            device: "a".into(),
            mapping: Default::default(),
        },
        None,
    )
    .unwrap();
    let until = |what: &str, ok: &dyn Fn(&tide_sync::Snapshot) -> bool| {
        let start = Instant::now();
        loop {
            let s = h.snapshot();
            if ok(&s) {
                return s;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "waiting for {what}: {:?} {:?}", s.phase, s.activity);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let at = |s: &tide_sync::Snapshot, f: &dyn Fn(&Activity) -> bool| s.activity.as_ref().is_some_and(f);

    let s = until("b.bin to upload", &|s| at(s, &|a| a.step == Step::Uploading && a.path == "b.bin" && a.done > 0));
    let a = s.activity.unwrap();
    assert_eq!((a.size, a.files_done, a.files_total, a.bytes_total), (BIG as u64, 1, 3, total));
    assert_eq!(a.bytes_done, 5 + a.done);
    assert!(a.speed > 0);
    assert_eq!(s.synced_files, 1, "counted before the pass ends");

    h.set_paused(true);
    let s = until("the pause", &|s| s.phase == Phase::Paused);
    assert!(s.synced_files < 3, "paused in the middle");
    assert!(s.activity.is_none());

    h.set_paused(false);
    let s = until("the end", &|s| s.phase == Phase::Idle);
    assert_eq!((s.synced_files, s.activity), (3, None));
    assert!(!s.recent.iter().any(|e| e.kind == EventKind::Error));
    h.stop();
}

#[test]
fn tideignore_filters_and_protects_existing_files() {
    let s = server();
    let (mut a, mut b) = (client(&s, "A"), client(&s, "B"));

    // First sync a file that will later be ignored: adding it to `.tideignore`
    // must NOT delete it from the server or the other client.
    a.write("legacy.log", b"keep on server");
    a.write("keep.txt", b"hello");
    assert_eq!(a.sync().uploaded, 2);
    assert_eq!(b.sync().downloaded, 2);

    // Now add `.tideignore` with dir rules, wildcards, anchored rules, and negation.
    a.write(
        ".tideignore",
        b"# build and dependencies\nnode_modules/\n*.log\n!important.log\n/dist/\n",
    );
    a.write("node_modules/pkg/index.js", b"ignored");
    a.write("app/node_modules/a.js", b"ignored nested");
    a.write("debug.log", b"ignored log");
    a.write("important.log", b"kept by negation");
    a.write("dist/bundle.js", b"ignored root dist");
    a.write("sub/dist/bundle.js", b"kept nested dist");

    let up = a.sync();
    // Only `.tideignore`, `important.log`, and `sub/dist/bundle.js` upload;
    // `legacy.log` is NOT deleted on the server.
    assert_eq!(up.uploaded, 3, "unexpected upload count");
    assert_eq!(up.deleted, 0, "ignored file must not be deleted on server");

    let down = b.sync();
    assert_eq!(down.downloaded, 3);
    assert_eq!(b.read("important.log").as_deref(), Some(b"kept by negation".as_slice()));
    assert_eq!(b.read("sub/dist/bundle.js").as_deref(), Some(b"kept nested dist".as_slice()));
    assert_eq!(b.read("legacy.log").as_deref(), Some(b"keep on server".as_slice()));
    assert!(b.read("debug.log").is_none());
    assert!(b.read("node_modules/pkg/index.js").is_none());
    assert!(b.read("dist/bundle.js").is_none());
}
