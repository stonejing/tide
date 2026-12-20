//! Files on demand against the real Cloud Files API: a server in this
//! process, a plain client that writes files, and an on-demand client whose
//! folder is a registered sync root.
//!
//! The sync root lives under `target/tmp` (Windows refuses roots in Temp).

#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cloud_filter::placeholder::{PinOptions, PinState, Placeholder};
use tide_cloud::{CloudFolder, SyncRoot, attributes, is_dehydrated};
use tide_sync::api::Api;
use tide_sync::state::StateDb;
use tide_sync::{Engine, Event, Mapping, PassStats};

const TOKEN: &str = "test-token-0123456789";

struct Server {
    url: String,
    _data: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

fn server() -> Server {
    let data = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let s = tide_server::Server::open(data.path(), TOKEN.into()).unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    rt.spawn(async move { axum::serve(listener, tide_server::router(s)).await.unwrap() });
    Server { url, _data: data, _rt: rt }
}

fn engine(server: &Server, folder: &Path, state: &Path, name: &str) -> Engine {
    let mut db = StateDb::open(state).unwrap();
    db.bind(&server.url, &folder.to_string_lossy()).unwrap();
    let sink = Arc::new(|_: &Event| {});
    let mut e = Engine::new(folder.to_path_buf(), Api::new(&server.url, TOKEN), db, name.into(), sink);
    e.set_use_trash(false);
    e
}

/// Content that spans several chunks and ends off a 4 KiB boundary.
fn content(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Writes dated a minute ago (the engine leaves fresh files for later).
fn write(path: &Path, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(60)).unwrap();
}

struct Rig {
    server: Server,
    plain: Engine,
    plain_dir: tempfile::TempDir,
    cloud: Option<Engine>,
    folder: PathBuf,
    root: SyncRoot,
    connection: Option<CloudFolder>,
    _state: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let server = server();
        let plain_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(plain_dir.path().join("f")).unwrap();
        let plain = engine(&server, &plain_dir.path().join("f"), &plain_dir.path().join("s.db"), "plain");

        // Unique per test: tests run in parallel, each with its own sync root.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("test-{}-{n}", std::process::id());
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(&name);
        fs::create_dir_all(&folder).unwrap();
        let root = SyncRoot::new(&name).unwrap();
        root.register(&folder, "Tide Test", r"%SystemRoot%\system32\charmap.exe,0").unwrap();

        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().join("s.db");
        let mut cloud = engine(&server, &folder, &state_path, "cloud");
        let (connection, provider) =
            tide_cloud::connect(&folder, Api::new(&server.url, TOKEN), state_path).unwrap();
        cloud.set_on_demand(provider);
        Rig { server, plain, plain_dir, cloud: Some(cloud), folder, root, connection: Some(connection), _state: state }
    }

    fn plain_path(&self, rel: &str) -> PathBuf {
        self.plain_dir.path().join("f").join(rel)
    }

    fn cloud_path(&self, rel: &str) -> PathBuf {
        self.folder.join(rel)
    }

    fn sync_plain(&mut self) -> PassStats {
        self.plain.pass().unwrap()
    }

    fn sync_cloud(&mut self) -> PassStats {
        self.cloud.as_mut().unwrap().pass().unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.cloud = None;
        self.connection = None;
        let _ = self.root.unregister();
        let _ = fs::remove_dir_all(&self.folder);
        let _ = &self.server;
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn dehydrated(p: &Path) -> bool {
    is_dehydrated(attributes(p).unwrap())
}

fn mtime(p: &Path) -> std::time::SystemTime {
    fs::metadata(p).unwrap().modified().unwrap()
}

#[test]
fn files_on_demand() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mut rig = Rig::new();
    let big = content(5 * 1024 * 1024 + 1234, 1);
    write(&rig.plain_path("docs/big.bin"), &big);
    write(&rig.plain_path("note.txt"), b"hello");
    write(&rig.plain_path("empty.txt"), b"");
    rig.sync_plain();

    // Files arrive as placeholders: right size and date, no content.
    rig.sync_cloud();
    let p = rig.cloud_path("docs/big.bin");
    assert_eq!(fs::metadata(&p).unwrap().len(), big.len() as u64);
    assert!(dehydrated(&p), "big.bin should be a placeholder");
    assert!(dehydrated(&rig.cloud_path("note.txt")));
    assert_eq!(fs::read(rig.cloud_path("empty.txt")).unwrap(), b"");
    let info = Placeholder::open(&p).unwrap().info().unwrap().unwrap();
    assert!(info.is_in_sync());
    let dated = mtime(&p);

    // Opening one downloads it.
    assert_eq!(fs::read(&p).unwrap(), big);
    assert!(!dehydrated(&p));
    assert_eq!(mtime(&p), dated);
    // ...which is not a local change.
    let s = rig.sync_cloud();
    assert_eq!((s.uploaded, s.errors), (0, 0));
    assert_eq!(mtime(&p), dated);

    // "Free up space".
    Placeholder::options()
        .write_access()
        .open(&p)
        .unwrap()
        .mark_pin(PinState::Unpinned, PinOptions::default())
        .unwrap();
    rig.sync_cloud();
    assert!(dehydrated(&p), "freed file should be dehydrated");
    let info = Placeholder::open(&p).unwrap().info().unwrap().unwrap();
    assert_eq!(info.pin_state(), PinState::Unspecified);
    assert_eq!(fs::metadata(&p).unwrap().len(), big.len() as u64);

    // "Always keep on this device".
    let note = rig.cloud_path("note.txt");
    Placeholder::options()
        .write_access()
        .open(&note)
        .unwrap()
        .mark_pin(PinState::Pinned, PinOptions::default())
        .unwrap();
    rig.sync_cloud();
    wait_until("the pinned file to download", || !dehydrated(&note));
    assert_eq!(fs::read(&note).unwrap(), b"hello");

    // A pinned file changed on the server comes down in full, still pinned.
    write(&rig.plain_path("note.txt"), b"hello again");
    rig.sync_plain();
    rig.sync_cloud();
    assert!(!dehydrated(&note));
    assert_eq!(fs::read(&note).unwrap(), b"hello again");
    let info = Placeholder::open(&note).unwrap().info().unwrap().unwrap();
    assert_eq!(info.pin_state(), PinState::Pinned);
    assert!(info.is_in_sync());

    // An unpinned file changed on the server becomes a new placeholder.
    let big2 = content(3 * 1024 * 1024 + 77, 2);
    write(&rig.plain_path("docs/big.bin"), &big2);
    rig.sync_plain();
    rig.sync_cloud();
    assert!(dehydrated(&p));
    assert_eq!(fs::read(&p).unwrap(), big2);

    // Edited here: uploads, and is in sync afterwards.
    write(&p, b"edited on the cloud side");
    let s = rig.sync_cloud();
    assert_eq!((s.uploaded, s.errors), (1, 0));
    assert!(Placeholder::open(&p).unwrap().info().unwrap().unwrap().is_in_sync());
    rig.sync_plain();
    assert_eq!(fs::read(rig.plain_path("docs/big.bin")).unwrap(), b"edited on the cloud side");

    // A new file made here becomes an in-sync placeholder after upload.
    let fresh = rig.cloud_path("docs/new.txt");
    write(&fresh, b"new");
    rig.sync_cloud();
    assert!(Placeholder::open(&fresh).unwrap().info().unwrap().unwrap().is_in_sync());
    rig.sync_plain();
    assert_eq!(fs::read(rig.plain_path("docs/new.txt")).unwrap(), b"new");

    // Deleting a placeholder that was never downloaded deletes it remotely.
    write(&rig.plain_path("gone.txt"), b"bye");
    rig.sync_plain();
    rig.sync_cloud();
    let gone = rig.cloud_path("gone.txt");
    assert!(dehydrated(&gone));
    fs::remove_file(&gone).unwrap();
    rig.sync_cloud();
    rig.sync_plain();
    assert!(!rig.plain_path("gone.txt").exists());

    // Deleted on the server: the placeholder goes too.
    fs::remove_file(rig.plain_path("docs/new.txt")).unwrap();
    rig.sync_plain();
    rig.sync_cloud();
    assert!(!fresh.exists());
}

/// Folders another provider manages (OneDrive here, when signed in) are
/// recognised, so they sync in full instead of nesting sync roots.
/// A directory another folder synced for a while (excluded here), then given
/// back: its placeholders open throughout and nothing fails afterwards. A
/// placeholder whose record was lost (as older versions left them) is
/// replaced instead of failing on every pass.
#[test]
fn excluded_directories_keep_their_placeholders() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mut rig = Rig::new();
    write(&rig.plain_path("Notes/a.md"), b"alpha");
    write(&rig.plain_path("Notes/b.md"), b"bravo");
    write(&rig.plain_path("top.txt"), b"top");
    rig.sync_plain();
    rig.sync_cloud();
    assert!(dehydrated(&rig.cloud_path("Notes/a.md")));

    // Another local folder takes /Notes over.
    rig.cloud.as_mut().unwrap().set_mapping(Mapping::new("", ["Notes".to_string()]));
    assert_eq!(rig.sync_cloud().errors, 0);
    assert_eq!(fs::read(rig.cloud_path("Notes/b.md")).unwrap(), b"bravo");
    assert!(dehydrated(&rig.cloud_path("Notes/a.md")));

    // And gives it back.
    rig.cloud.as_mut().unwrap().set_mapping(Mapping::new("", Vec::<String>::new()));
    for _ in 0..2 {
        assert_eq!(rig.sync_cloud().errors, 0);
    }
    assert_eq!(fs::read(rig.cloud_path("Notes/a.md")).unwrap(), b"alpha");

    // A placeholder without a record.
    write(&rig.plain_path("Notes/c.md"), b"charlie");
    rig.sync_plain();
    rig.sync_cloud();
    let c = rig.cloud_path("Notes/c.md");
    assert!(dehydrated(&c));
    StateDb::open(&rig._state.path().join("s.db"))
        .unwrap()
        .remove(&tide_proto::path_key("Notes/c.md"))
        .unwrap();
    for _ in 0..3 {
        rig.sync_cloud();
    }
    assert_eq!(fs::read(&c).unwrap(), b"charlie");
    assert_eq!(rig.sync_cloud().errors, 0);
}

#[test]
fn onedrive_folders_are_recognised() {
    let Some(onedrive) = std::env::var_os("OneDrive").map(PathBuf::from).filter(|p| p.is_dir()) else {
        return;
    };
    let found = tide_cloud::foreign_root(&onedrive.join("文档"));
    assert!(found.is_some(), "{} should be another provider's", onedrive.display());
    println!("{} -> {found:?}", onedrive.display());
    assert_eq!(tide_cloud::foreign_root(Path::new(env!("CARGO_TARGET_TMPDIR"))), None);
}

/// What File Explorer's Status column shows: files waiting for their upload
/// as not in sync yet, uploaded ones and folders without files as in sync.
#[test]
fn explorer_status() {
    let mut rig = Rig::new();
    write(&rig.plain_path("online.txt"), b"hello");
    rig.sync_plain();
    rig.sync_cloud();
    let in_sync = |p: &Path| Placeholder::open(p).unwrap().info().unwrap().is_some_and(|i| i.is_in_sync());

    let (file, empty, inner) = (rig.cloud_path("sub/new.txt"), rig.cloud_path("empty"), rig.cloud_path("empty/inner"));
    write(&file, b"new");
    fs::create_dir_all(&inner).unwrap();
    assert!(!in_sync(&file) && !in_sync(&empty));

    let s = rig.sync_cloud();
    assert_eq!((s.uploaded, s.errors), (1, 0));
    for p in [&file, &rig.cloud_path("sub"), &empty, &inner, &rig.cloud_path("online.txt")] {
        assert!(in_sync(p), "{} should be in sync", p.display());
    }
    assert!(dehydrated(&rig.cloud_path("online.txt")));
    assert!(!dehydrated(&file));
}
