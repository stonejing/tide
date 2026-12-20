//! Files on demand for Windows, the way OneDrive does it: the sync folder is
//! registered as a Cloud Files sync root, files from the server arrive as
//! placeholders (name, size, dates, no content) and are downloaded when
//! something opens them. File Explorer shows the folder in its navigation
//! pane, each file's state as an icon, and "Always keep on this device" /
//! "Free up space" in the context menu.
//!
//! - [`SyncRoot`] registers and unregisters the folder with Windows.
//! - [`connect`] starts serving the folder's placeholders and returns the
//!   [`OnDemand`] provider to hand to the sync engine.
//!
//! The content of a placeholder is fetched by the callback in [`Filter`]:
//! it looks the file up in the sync state (the chunk list of the version
//! the placeholder stands for) and streams those chunks from the server.

#![cfg(windows)]

pub mod explorer;
pub mod nav;

use std::collections::{HashMap, HashSet};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::ext::FileExt;
use cloud_filter::filter::{Request, SyncFilter, info, ticket};
use cloud_filter::metadata::{Metadata, MetadataExt};
use cloud_filter::placeholder::{ConvertOptions, PinOptions, PinState, Placeholder, UpdateOptions};
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use cloud_filter::root::{
    Connection, HydrationPolicy, HydrationType, PopulationType, ProtectionMode, SecurityId, Session, SyncRootId,
    SyncRootIdBuilder, SyncRootInfo,
};
use cloud_filter::utility::WriteAt;
use tide_proto::{Entry, path_key};
use tide_sync::OnDemand;
use tide_sync::api::{Api, is_offline};
use tide_sync::local::{self, LocalFile};
use tide_sync::state::{Base, StateDb};

const PROVIDER: &str = "Tide";

const ATTR_OFFLINE: u32 = 0x1000;
const ATTR_PINNED: u32 = 0x8_0000;
const ATTR_UNPINNED: u32 = 0x10_0000;
const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Is the content of a file with these attributes still on the server only?
pub fn is_dehydrated(attributes: u32) -> bool {
    attributes & (ATTR_OFFLINE | ATTR_RECALL_ON_DATA_ACCESS) != 0
}

pub fn is_pinned(attributes: u32) -> bool {
    attributes & ATTR_PINNED != 0
}

pub fn is_unpinned(attributes: u32) -> bool {
    attributes & ATTR_UNPINNED != 0
}

pub fn attributes(path: &Path) -> Option<u32> {
    use std::os::windows::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).ok().map(|m| m.file_attributes())
}

/// `\\?\D:\x` -> `D:\x`: the shell and the sync root registry want plain paths.
pub(crate) fn plain(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

// ---- registration ----

/// The folder's registration with Windows as a sync root. One per account
/// name; the desktop app uses one, tests their own.
pub struct SyncRoot {
    id: SyncRootId,
}

/// A stable 64-bit hash (FNV-1a) of a folder path, case-insensitively: names
/// a folder's registration and its navigation pane entry.
pub fn folder_hash(folder: &Path) -> u64 {
    let text = plain(folder).to_string_lossy().trim_end_matches('\\').to_lowercase();
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// The sync roots registered by Tide on this computer, with their folders.
pub fn tide_roots() -> Vec<(SyncRoot, PathBuf)> {
    let Ok(roots) = cloud_filter::root::active_roots() else { return Vec::new() };
    roots
        .into_iter()
        .filter(|info| info.id().to_os_string().to_string_lossy().starts_with(&format!("{PROVIDER}!")))
        .map(|info| (SyncRoot { id: info.id() }, info.path()))
        .collect()
}

/// The display name of another provider's sync root (OneDrive, say) that
/// holds `folder` or lies inside it. Windows will not nest sync roots, so
/// such a folder can only be synced in full.
pub fn foreign_root(folder: &Path) -> Option<String> {
    let folder = plain(folder);
    let roots = cloud_filter::root::active_roots().ok()?;
    roots.into_iter().find_map(|info| {
        let id = info.id().to_os_string().to_string_lossy().into_owned();
        if id.starts_with(&format!("{PROVIDER}!")) {
            return None;
        }
        let root = plain(&info.path());
        let (a, b) = (folder.to_string_lossy().to_lowercase(), root.to_string_lossy().to_lowercase());
        let nested = |inner: &str, outer: &str| {
            inner == outer || (inner.starts_with(outer) && inner[outer.len()..].starts_with('\\'))
        };
        (nested(&a, &b) || nested(&b, &a)).then(|| {
            let name = info.display_name().to_string_lossy().into_owned();
            if name.is_empty() { id.split('!').next().unwrap_or("").to_owned() } else { name }
        })
    })
}

impl SyncRoot {
    /// The registration for `folder` (one per folder).
    pub fn for_folder(folder: &Path) -> anyhow::Result<Self> {
        Self::new(&format!("{:016x}", folder_hash(folder)))
    }

    pub fn new(account: &str) -> anyhow::Result<Self> {
        let id = SyncRootIdBuilder::new(PROVIDER)
            .user_security_id(SecurityId::current_user()?)
            .account_name(account)
            .build();
        Ok(Self { id })
    }

    /// Is this the registration [`Self::for_folder`] gives `folder`?
    pub fn is_for(&self, folder: &Path) -> bool {
        Self::for_folder(folder).is_ok_and(|r| r.id.to_os_string() == self.id.to_os_string())
    }

    /// The folder this root is registered for, if any.
    pub fn folder(&self) -> Option<PathBuf> {
        if !self.id.is_registered().unwrap_or(false) {
            return None;
        }
        self.id.info().ok().map(|i| i.path())
    }

    /// Registers `folder` (must be on NTFS), replacing a registration of
    /// another folder. `icon` is an icon resource such as `C:\app.exe,0`.
    pub fn register(&self, folder: &Path, display_name: &str, icon: &str) -> anyhow::Result<()> {
        let folder = plain(folder);
        let _one = registering();
        if let Some(old) = self.folder() {
            if old.as_os_str().eq_ignore_ascii_case(folder.as_os_str()) {
                if let Ok(info) = self.id.info()
                    && info.icon().to_string_lossy() == icon
                    && info.display_name().to_string_lossy() == display_name
                {
                    return Ok(());
                }
            } else {
                self.unregister_locked()?;
            }
        }
        self.id
            .register(
                SyncRootInfo::default()
                    .with_display_name(display_name)
                    .with_icon(icon)
                    .with_version(env!("CARGO_PKG_VERSION"))
                    .with_hydration_type(HydrationType::Full)
                    .with_hydration_policy(HydrationPolicy::AutoDehydrationAllowed)
                    .with_population_type(PopulationType::AlwaysFull)
                    .with_protection_mode(ProtectionMode::Personal)
                    .with_allow_pinning(true)
                    .with_path(&folder)
                    .with_context(|| format!("{} cannot be a sync root", folder.display()))?,
            )
            .with_context(|| format!("registering {} with Windows", folder.display()))?;
        explorer::refresh(&folder); // For the Status column.
        Ok(())
    }

    /// Ends the registration. Windows turns downloaded files into plain
    /// ones and deletes the rest (they are on the server). Disconnect first.
    pub fn unregister(&self) -> anyhow::Result<()> {
        let _one = registering();
        self.unregister_locked()
    }

    fn unregister_locked(&self) -> anyhow::Result<()> {
        if self.id.is_registered().unwrap_or(false) {
            self.id.unregister().context("unregistering the sync root")?;
        }
        Ok(())
    }
}

/// Held while Windows' list of sync roots is changed: registering several at
/// once can fail with "element not found".
fn registering() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- serving content ----

struct Shared {
    root: PathBuf,
    api: Api,
    state_path: PathBuf,
    db: Mutex<Option<StateDb>>,
}

impl Shared {
    fn base(&self, key: &str) -> anyhow::Result<Option<Base>> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        if db.is_none() {
            *db = Some(StateDb::open(&self.state_path)?);
        }
        db.as_ref().unwrap().get(key)
    }

    fn rel(&self, full: &Path) -> Option<String> {
        let rel = plain(full).strip_prefix(plain(&self.root)).ok()?.to_path_buf();
        let parts: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        Some(parts.join("/"))
    }
}

/// A placeholder's identity: the server version it stands for, then the
/// path key of the state entry holding its chunks.
fn identity(key: &str, version: i64) -> Vec<u8> {
    let mut blob = version.to_le_bytes().to_vec();
    if key.len() <= 3_000 {
        blob.extend_from_slice(key.as_bytes());
    }
    blob
}

fn parse_identity(blob: &[u8]) -> Option<(i64, &str)> {
    let version = i64::from_le_bytes(blob.get(..8)?.try_into().ok()?);
    Some((version, std::str::from_utf8(&blob[8..]).ok()?))
}

/// The Cloud Files callbacks.
pub struct Filter {
    shared: Arc<Shared>,
}

const BLOCK: u64 = 4096;

impl Filter {
    fn fetch(&self, request: &Request, ticket: &ticket::FetchData, range: std::ops::Range<u64>) -> anyhow::Result<()> {
        let (version, key) = parse_identity(request.file_blob()).context("placeholder without identity")?;
        let key = if key.is_empty() {
            path_key(&self.shared.rel(&request.path()).context("file outside the sync root")?)
        } else {
            key.to_owned()
        };
        // The engine records a version right after placing it: wait for that.
        let mut base = None;
        for _ in 0..50 {
            base = self.shared.base(&key)?;
            if base.as_ref().is_some_and(|b| b.version >= version) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let base = base.with_context(|| format!("no record of {key}"))?;
        ensure!(base.version == version, "{key} is at version {} but the file stands for {version}", base.version);
        let size = request.file_size();
        ensure!(base.size == size, "{key}: recorded size {} but the file says {size}", base.size);

        let end = range.end.min(size);
        let mut pos = range.start - range.start % BLOCK;
        let mut buf: Vec<u8> = Vec::new(); // bytes from `pos` on
        let mut off = 0u64;
        for c in &base.chunks {
            let (start, stop) = (off, off + c.n as u64);
            off = stop;
            if stop <= pos {
                continue;
            }
            if start >= end {
                break;
            }
            let data = self.shared.api.get_chunk(&c.h)?;
            ensure!(data.len() as u64 == c.n as u64, "chunk {} has the wrong size", c.h);
            // The next byte wanted is at `pos + buf.len()`.
            let from = (pos + buf.len() as u64).saturating_sub(start) as usize;
            let to = (end.min(stop) - start) as usize;
            if from < to {
                buf.extend_from_slice(&data[from..to]);
            }
            let whole = buf.len() as u64 / BLOCK * BLOCK;
            if whole > 0 {
                ticket.write_at(&buf[..whole as usize], pos)?;
                pos += whole;
                buf.drain(..whole as usize);
                let _ = ticket.report_progress(size, pos);
            }
        }
        if !buf.is_empty() {
            ticket.write_at(&buf, pos)?;
            pos += buf.len() as u64;
        }
        ensure!(pos >= end, "the recorded chunks of {key} end at {pos}, short of {end}");
        Ok(())
    }
}

impl SyncFilter for Filter {
    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let range = info.required_file_range();
        match self.fetch(&request, &ticket, range) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!("downloading {}: {e:#}", request.path().display());
                Err(if is_offline(&e) { CloudErrorKind::NetworkUnavailable } else { CloudErrorKind::Unsuccessful })
            }
        }
    }

    // The engine notices deletions, renames and freed files by scanning;
    // Windows only needs to hear that they are fine.
    fn delete(&self, _: Request, ticket: ticket::Delete, _: info::Delete) -> CResult<()> {
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn rename(&self, _: Request, ticket: ticket::Rename, _: info::Rename) -> CResult<()> {
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn dehydrate(&self, _: Request, ticket: ticket::Dehydrate, _: info::Dehydrate) -> CResult<()> {
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }
}

/// The live connection between Windows and this process for the folder;
/// placeholders can be opened while it is alive. Dropping it disconnects.
pub struct CloudFolder {
    _connection: Connection<Filter>,
}

/// Connects the registered sync root at `folder`. `api` and `state_path`
/// are the engine's: the callback reads chunk lists from that state.
pub fn connect(folder: &Path, api: Api, state_path: PathBuf) -> anyhow::Result<(CloudFolder, Box<dyn OnDemand>)> {
    let shared = Arc::new(Shared {
        root: folder.to_path_buf(),
        api,
        state_path,
        db: Mutex::new(None),
    });
    let connection = Session::new()
        .connect(plain(folder), Filter { shared: shared.clone() })
        .with_context(|| format!("connecting {} to Windows", folder.display()))?;
    if let Ok(mut root) = Placeholder::options().write_access().open(plain(folder)) {
        let _ = root.mark_in_sync(true, None);
    }
    let provider = Provider {
        known: HashMap::new(),
        dirs: HashSet::new(),
        repin: HashSet::new(),
        busy: Arc::new(Mutex::new(HashSet::new())),
    };
    Ok((CloudFolder { _connection: connection }, Box::new(provider)))
}

// ---- the engine's side ----

struct Provider {
    /// Files known to be in-sync placeholders, by key, with their version.
    known: HashMap<String, i64>,
    /// Folders made placeholders.
    dirs: HashSet<PathBuf>,
    /// Pinned files being replaced by a full download: pin them again.
    repin: HashSet<String>,
    /// Files being downloaded in the background.
    busy: Arc<Mutex<HashSet<PathBuf>>>,
}

/// Unix ms -> Windows file time (100 ns since 1601).
fn file_time(ms: i64) -> i64 {
    ms * 10_000 + 116_444_736_000_000_000
}

impl Provider {
    /// Makes every folder from the root down to `dir` an in-sync
    /// placeholder folder, creating missing ones.
    fn ensure_dirs(&mut self, root: &Path, dir: &Path) -> anyhow::Result<()> {
        let Ok(rel) = dir.strip_prefix(root) else { return Ok(()) };
        let mut cur = root.to_path_buf();
        for part in rel.components() {
            cur.push(part);
            if self.dirs.contains(&cur) {
                continue;
            }
            if !cur.is_dir() {
                std::fs::create_dir(&cur).with_context(|| format!("creating {}", cur.display()))?;
            }
            let mut ph = Placeholder::options().write_access().open(&cur)?;
            match ph.info()? {
                None => {
                    ph.convert_to_placeholder(ConvertOptions::default().mark_in_sync(), None)?;
                }
                Some(info) if !info.is_in_sync() => {
                    ph.mark_in_sync(true, None)?;
                }
                Some(_) => {}
            }
            self.dirs.insert(cur.clone());
        }
        Ok(())
    }

    fn parent_pinned(root: &Path, path: &Path) -> bool {
        let mut dir = path.parent();
        while let Some(d) = dir {
            if attributes(d).is_some_and(is_pinned) {
                return true;
            }
            if d == root {
                break;
            }
            dir = d.parent();
        }
        false
    }

    fn hydrate_later(&self, path: PathBuf) {
        if !self.busy.lock().unwrap().insert(path.clone()) {
            return;
        }
        let busy = self.busy.clone();
        std::thread::spawn(move || {
            let result = Placeholder::open(&path).and_then(|mut ph| ph.hydrate(..));
            if let Err(e) = result {
                tracing::warn!("downloading {} to keep it on this device: {e}", path.display());
            }
            busy.lock().unwrap().remove(&path);
        });
    }

    fn free(&self, path: &Path) -> anyhow::Result<()> {
        if self.busy.lock().unwrap().contains(path) {
            return Ok(());
        }
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(0)
            .open(path)
            .context("the file is open")?;
        file.dehydrate(..)?;
        drop(file);
        // Freed once: the file stays local again when next opened.
        Placeholder::options().write_access().open(path)?.mark_pin(PinState::Unspecified, PinOptions::default())?;
        Ok(())
    }
}

impl OnDemand for Provider {
    fn place(&mut self, root: &Path, rel: &str, remote: &Entry) -> anyhow::Result<bool> {
        let root = &plain(root);
        let key = path_key(rel);
        let path = local::abs(root, rel);
        let attrs = attributes(&path);
        let pinned = match attrs {
            Some(a) => is_pinned(a),
            None => Self::parent_pinned(root, &path),
        };
        if pinned {
            self.repin.insert(key);
            return Ok(false);
        }
        if remote.size == 0 {
            return Ok(false); // Nothing to fetch later.
        }
        let parent = path.parent().context("no parent folder")?;
        self.ensure_dirs(root, parent)?;
        let name = path.file_name().context("no file name")?;
        let t = file_time(remote.mtime);
        let meta = Metadata::file().size(remote.size).creation_time(t).last_write_time(t).change_time(t);
        let blob = identity(&key, remote.version);
        if attrs.is_some() {
            // The engine only replaces a file that has not changed since it
            // was synced. A placeholder is updated in place (superseding it
            // would keep its old identity); a plain file makes way.
            let file = std::fs::OpenOptions::new()
                .access_mode(0)
                .share_mode(0)
                .open(&path)
                .with_context(|| format!("{rel} is in use"))?;
            let mut ph = Placeholder::from(file);
            if ph.info()?.is_some() {
                ph.update(UpdateOptions::default().metadata(meta).blob(&blob).mark_in_sync().dehydrate(), None)
                    .with_context(|| format!("updating the placeholder of {rel}"))?;
                self.known.insert(key, remote.version);
                return Ok(true);
            }
            drop(ph);
            std::fs::remove_file(&path).with_context(|| format!("replacing {rel}"))?;
        }
        PlaceholderCreateInfo::new(name)
            .metadata(meta)
            .blob(blob)
            .mark_in_sync()
            .create(parent)
            .with_context(|| format!("creating the placeholder of {rel}"))?;
        self.known.insert(key, remote.version);
        Ok(true)
    }

    fn synced(&mut self, root: &Path, rel: &str, base: &Base) -> anyhow::Result<()> {
        let root = &plain(root);
        let key = path_key(rel);
        let path = local::abs(root, rel);
        if let Some(parent) = path.parent() {
            self.ensure_dirs(root, parent)?;
        }
        let blob = identity(&key, base.version);
        // A plain Win32 handle: converting refuses the oplock handles of
        // `Placeholder::open`. Shared, so an editor holding the file is fine.
        let mut ph = Placeholder::from(std::fs::OpenOptions::new().write(true).open(&path)?);
        match ph.info()? {
            None => {
                ph.convert_to_placeholder(ConvertOptions::default().blob(blob).mark_in_sync(), None)?;
            }
            Some(_) => {
                ph.update(UpdateOptions::default().blob(&blob).mark_in_sync(), None)?;
            }
        }
        if self.repin.remove(&key) {
            ph.mark_pin(PinState::Pinned, PinOptions::default())?;
        }
        self.known.insert(key, base.version);
        Ok(())
    }

    fn scanned(&mut self, root: &Path, files: &[LocalFile], dirs: &[String], bases: &HashMap<String, Base>) {
        let root = &plain(root);
        // Folders become in-sync placeholders with their first synced file.
        // One without files has nothing to wait for; left alone, Explorer
        // would show it as syncing forever.
        let mut filled: HashSet<&str> = HashSet::new();
        for f in files {
            let mut path = f.path.as_str();
            while let Some((dir, _)) = path.rsplit_once('/') {
                if !filled.insert(dir) {
                    break;
                }
                path = dir;
            }
        }
        for dir in dirs.iter().filter(|d| !filled.contains(d.as_str())) {
            if let Err(e) = self.ensure_dirs(root, &local::abs(root, dir)) {
                tracing::debug!("marking the empty folder {dir}: {e:#}");
            }
        }
        for f in files {
            let key = path_key(&f.path);
            let Some(base) = bases.get(&key) else { continue };
            if base.size != f.size || base.lmtime != f.mtime || base.path != f.path {
                continue; // Changed here: the upload marks it once done.
            }
            if self.known.get(&key) != Some(&base.version)
                && let Err(e) = self.synced(root, &f.path, base)
            {
                tracing::debug!("adopting {}: {e:#}", f.path);
                continue;
            }
            let path = local::abs(root, &f.path);
            let a = f.attributes;
            if is_pinned(a) && is_dehydrated(a) {
                self.hydrate_later(path);
            } else if is_unpinned(a) {
                let result = if is_dehydrated(a) {
                    Placeholder::options()
                        .write_access()
                        .open(&path)
                        .and_then(|mut ph| ph.mark_pin(PinState::Unspecified, PinOptions::default()).map(|_| ()))
                        .map_err(Into::into)
                } else {
                    self.free(&path)
                };
                if let Err(e) = result {
                    tracing::debug!("freeing {}: {e:#}", f.path);
                }
            }
        }
    }
}

/// Fails unless `folder` can hold placeholders (an NTFS volume).
pub fn check_supported() -> anyhow::Result<()> {
    if !cloud_filter::root::is_supported().unwrap_or(false) {
        bail!("this version of Windows does not support files on demand");
    }
    Ok(())
}
