//! One sync pass: pull what changed on the server, then push what changed
//! in the folder.
//!
//! Each file is merged three ways: the local file, the server's entry and
//! the base both last agreed on (`state`). Only one side changed: that side
//! wins. Both changed to the same content: nothing to do. Both changed
//! differently: the server's version takes the name and the local one is
//! kept beside it as a conflict copy, which the push then uploads. Nothing
//! is ever overwritten without a copy, and local deletions go to the
//! recycle bin.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, bail};
use tide_proto::{CommitReq, DeleteReq, Entry, path_key};

use crate::api::{Api, Outcome};
use crate::local::{self, AtomicWrite, LocalFile};
use crate::mapping::Mapping;
use crate::ondemand::OnDemand;
use crate::progress::{Progress, Step, is_interrupted};
use crate::state::{Base, StateDb};

/// Files modified more recently than this are left for a later pass: they
/// are probably still being written.
const SETTLE_MS: i64 = 2000;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`: a placeholder whose content is
/// still on the server.
const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// A folder found empty after this many files were synced is not taken as
/// "delete them all".
const EMPTY_GUARD: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EventKind {
    Uploaded,
    Downloaded,
    /// Deleted here because it was deleted on the server.
    DeletedLocal,
    /// Deleted on the server because it was deleted here.
    DeletedRemote,
    /// Both sides changed; the local version was kept as `detail`.
    Conflict,
    /// Not synced: `detail` says why.
    Skipped,
    /// In sync, direction unknown: history rebuilt from the state database
    /// for a client that kept none (`at` is the file's time).
    Synced,
    Error,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Event {
    pub kind: EventKind,
    pub path: String,
    pub detail: String,
    /// Unix ms.
    pub at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct PassStats {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
    pub conflicts: u32,
    pub errors: u32,
    /// Some files were left for later (still being written, or in use).
    pub dirty: bool,
}

pub type Sink = Arc<dyn Fn(&Event) + Send + Sync>;

pub struct Engine {
    root: PathBuf,
    api: Api,
    state: StateDb,
    device: String,
    sink: Sink,
    stats: PassStats,
    use_trash: bool,
    on_demand: Option<Box<dyn OnDemand>>,
    map: Mapping,
    progress: Progress,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Engine {
    pub fn new(root: PathBuf, api: Api, state: StateDb, device: String, sink: Sink) -> Self {
        Self { root, api, state, device, sink, stats: PassStats::default(), use_trash: true, on_demand: None, map: Mapping::default(), progress: Progress::default() }
    }

    /// Whether files deleted on the server go to the recycle bin here (the
    /// default) or are deleted outright.
    pub fn set_use_trash(&mut self, on: bool) {
        self.use_trash = on;
    }

    /// Keeps files from the server as placeholders through `provider`
    /// instead of downloading them.
    pub fn set_on_demand(&mut self, provider: Box<dyn OnDemand>) {
        self.on_demand = Some(provider);
    }

    /// Syncs the folder with a server directory instead of the whole server.
    pub fn set_mapping(&mut self, map: Mapping) {
        // Entries of a directory that was left out were passed over: when
        // the left-out directories change, read the server's changes again
        // from the start (what is already here is skipped).
        let mut exclude: Vec<String> = map.exclude.iter().map(|d| path_key(d)).collect();
        exclude.sort();
        let exclude = exclude.join("
");
        // Not recorded (state from before this was kept): read again once.
        let before = self.state.get_meta("exclude").ok().flatten();
        if before.as_deref() != Some(exclude.as_str()) {
            let _ = self.state.set_cursor(0);
            let _ = self.state.set_meta("exclude", &exclude);
        }
        self.map = map;
    }

    /// What the pass at hand is doing; also stops it.
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    pub fn api(&self) -> &Api {
        &self.api
    }

    pub fn cursor(&self) -> i64 {
        self.state.cursor().unwrap_or(0)
    }

    pub fn synced_files(&self) -> u64 {
        self.state.count().unwrap_or(0)
    }

    fn emit(&mut self, kind: EventKind, path: &str, detail: impl Into<String>) {
        match kind {
            EventKind::Uploaded => self.stats.uploaded += 1,
            EventKind::Downloaded => self.stats.downloaded += 1,
            EventKind::DeletedLocal | EventKind::DeletedRemote => self.stats.deleted += 1,
            EventKind::Conflict => self.stats.conflicts += 1,
            EventKind::Error => self.stats.errors += 1,
            EventKind::Skipped | EventKind::Synced => {}
        }
        let event = Event { kind, path: path.to_owned(), detail: detail.into(), at: now_ms() };
        tracing::info!("{:?} {} {}", event.kind, event.path, event.detail);
        (self.sink)(&event);
    }

    /// Runs one full pass.
    pub fn pass(&mut self) -> anyhow::Result<PassStats> {
        self.stats = PassStats::default();
        self.progress.begin();
        if !self.root.is_dir() {
            bail!("the sync folder {} is missing", self.root.display());
        }
        self.pull()?;
        if self.push()? {
            // The server moved on under us: take its changes (this makes
            // the conflict copies), then push those.
            self.pull()?;
            self.push()?;
        }
        self.progress.begin();
        Ok(std::mem::take(&mut self.stats))
    }

    // ---- pull ----

    fn pull(&mut self) -> anyhow::Result<()> {
        for (key, entry) in self.state.pending()? {
            self.progress.check()?;
            match self.apply_remote(&entry) {
                Ok(()) => self.state.remove_pending(&key)?,
                Err(e) if aborts(&e) => return Err(e),
                Err(e) => {
                    self.stats.dirty = true;
                    tracing::warn!("still cannot apply {}: {e:#}", entry.path);
                }
            }
        }
        loop {
            let resp = self.api.changes(self.state.cursor()?, 0)?;
            // Whole files only: a placeholder is there at once.
            if self.on_demand.is_none() {
                let (mut files, mut bytes) = (0, 0);
                for remote in resp.entries.iter().filter(|r| !r.deleted) {
                    let Some(path) = self.map.to_local(&remote.path) else { continue };
                    if self.state.get(&path_key(&path))?.is_none_or(|b| b.version < remote.version) {
                        files += 1;
                        bytes += remote.size;
                    }
                }
                self.progress.expect(files, bytes);
            }
            for remote in &resp.entries {
                self.progress.check()?;
                // Entries in local paths from here on; others are not ours.
                let Some(path) = self.map.to_local(&remote.path) else {
                    self.state.set_cursor(remote.version)?;
                    continue;
                };
                let entry = &Entry { path, ..remote.clone() };
                let key = path_key(&entry.path);
                match self.apply_remote(entry) {
                    Ok(()) => self.state.remove_pending(&key)?,
                    Err(e) if aborts(&e) => return Err(e),
                    Err(e) => {
                        // Keep going; retry this one on the next pass.
                        self.state.put_pending(&key, entry)?;
                        self.stats.dirty = true;
                        self.emit(EventKind::Error, &entry.path, format!("{e:#}"));
                    }
                }
                self.state.set_cursor(entry.version)?;
            }
            if !resp.more {
                return Ok(());
            }
        }
    }

    fn apply_remote(&mut self, remote: &Entry) -> anyhow::Result<()> {
        let key = path_key(&remote.path);
        let ignore = local::IgnoreRules::load(&self.root);
        if ignore.is_ignored(&remote.path, false) {
            self.state.remove(&key)?;
            return Ok(());
        }
        let base = self.state.get(&key)?;
        if base.as_ref().is_some_and(|b| b.version >= remote.version) {
            return Ok(()); // Already have it (often our own commit).
        }
        // A rename in case only: the local file goes by the base's name.
        let local_path = base.as_ref().map(|b| b.path.clone()).unwrap_or_else(|| remote.path.clone());
        let local = local::stat(&self.root, &local_path);
        let unchanged = match (&base, local) {
            (Some(b), Some((size, mtime))) => b.size == size && b.lmtime == mtime,
            (None, None) => true,
            _ => false,
        };

        if remote.deleted {
            if unchanged
                && local.is_some() {
                    local::remove(&self.root, &local_path, self.use_trash)?;
                    self.emit(EventKind::DeletedLocal, &local_path, "");
                }
            // Changed here: keep it; with no base it uploads as a new file.
            self.state.remove(&key)?;
            return Ok(());
        }

        if unchanged || local.is_none() {
            // Only the server changed (or the local copy was deleted while
            // the server's changed: the edit wins over the deletion).
            let reuse = if unchanged { base.as_ref() } else { None };
            self.materialize(remote, &local_path, reuse)?;
            self.emit(EventKind::Downloaded, &remote.path, "");
            return Ok(());
        }

        // Changed on both sides.
        let (size, mtime) = local.unwrap();
        let abs = local::abs(&self.root, &local_path);
        let hash = local::chunk_file(&abs)?.hash;
        if hash == remote.hash {
            let base = base_of(remote, size, mtime);
            self.state.put(&key, &base)?;
            self.mark_synced(&local_path, &base);
            return Ok(());
        }
        let copy = local::conflict_name(&local_path, &self.device);
        std::fs::rename(&abs, local::abs(&self.root, &copy))
            .with_context(|| format!("keeping {local_path} as {copy}"))?;
        self.materialize(remote, &remote.path, None)?;
        self.emit(EventKind::Conflict, &remote.path, copy);
        Ok(())
    }

    /// Makes the file at `local_path` the server's `remote` (renamed to the
    /// server's spelling): a placeholder when an on-demand provider takes
    /// it, else the full content.
    fn materialize(&mut self, remote: &Entry, local_path: &str, reuse: Option<&Base>) -> anyhow::Result<()> {
        if local_path != remote.path && local::stat(&self.root, local_path).is_some() {
            std::fs::rename(local::abs(&self.root, local_path), local::abs(&self.root, &remote.path))
                .with_context(|| format!("renaming {local_path} to {}", remote.path))?;
        }
        if let Some(provider) = self.on_demand.as_mut()
            && provider.place(&self.root, &remote.path, remote)?
        {
            let (size, mtime) = local::stat(&self.root, &remote.path).context("placeholder missing after creation")?;
            self.state.put(&path_key(&remote.path), &base_of(remote, size, mtime))?;
            return Ok(());
        }
        self.download(remote, reuse)?;
        Ok(())
    }

    fn mark_synced(&mut self, rel: &str, base: &Base) {
        if let Some(provider) = self.on_demand.as_mut()
            && let Err(e) = provider.synced(&self.root, rel, base)
        {
            tracing::warn!("marking {rel} in sync: {e:#}");
        }
    }

    /// Writes `remote` in full. Chunks the old local copy (`reuse`) shares
    /// with it are read from disk instead of downloaded.
    fn download(&mut self, remote: &Entry, reuse: Option<&Base>) -> anyhow::Result<()> {
        self.progress.file(Step::Downloading, &remote.path, remote.size);
        let result = self.download_file(remote, reuse);
        self.progress.file_done();
        result
    }

    fn download_file(&mut self, remote: &Entry, reuse: Option<&Base>) -> anyhow::Result<()> {
        let dest = local::abs(&self.root, &remote.path);
        let mut old: Option<(File, HashMap<&str, u64>)> = None;
        if let Some(base) = reuse
            && let Ok(file) = File::open(&dest) {
                let mut offsets = HashMap::new();
                let mut off = 0;
                for c in &base.chunks {
                    offsets.entry(c.h.as_str()).or_insert(off);
                    off += c.n as u64;
                }
                old = Some((file, offsets));
            }

        let mut out = AtomicWrite::create(dest.clone())?;
        for c in &remote.chunks {
            let local = old.as_mut().and_then(|(file, offsets)| {
                let off = *offsets.get(c.h.as_str())?;
                let data = local::read_range(file, off, c.n).ok()?;
                (blake3::hash(&data).to_hex().as_str() == c.h).then_some(data)
            });
            let wire = if local.is_some() { 0 } else { c.n as u64 };
            let data = match local {
                Some(d) => d,
                None => self.api.get_chunk(&c.h)?,
            };
            out.write(&data)?;
            self.progress.advance(c.n as u64, wire);
            self.progress.check()?;
        }
        drop(old);
        if out.hasher.finalize().to_hex().as_str() != remote.hash {
            bail!("downloaded content of {} does not match its hash", remote.path);
        }
        out.finish(remote.mtime)?;
        let (size, mtime) = local::stat(&self.root, &remote.path).context("file vanished after download")?;
        let base = base_of(remote, size, mtime);
        self.state.put(&path_key(&remote.path), &base)?;
        self.mark_synced(&remote.path, &base);
        Ok(())
    }

    // ---- push ----

    /// Returns whether a commit conflicted (the caller pulls again).
    fn push(&mut self) -> anyhow::Result<bool> {
        self.progress.begin();
        let ignore = local::IgnoreRules::load(&self.root);
        let scan = local::scan_with_ignore(&self.root, &ignore)?;
        let bases: HashMap<String, Base> = self.state.all()?.into_iter().collect();
        // A folder that suddenly holds nothing is far more often an unplugged
        // drive or a broken mount than a deliberate wipe.
        if scan.files.is_empty() && bases.len() >= EMPTY_GUARD {
            bail!(
                "the sync folder is empty but {} files were synced; not deleting them on the server \
                 (if you really emptied the folder, delete the files on the server)",
                bases.len()
            );
        }
        for path in &scan.skipped {
            tracing::debug!("skipping {path}: name not allowed");
        }
        if let Some(provider) = self.on_demand.as_mut() {
            provider.scanned(&self.root, &scan.files, &scan.dirs, &bases);
        }

        let mut conflicted = false;
        let mut seen = HashSet::new();
        let now = now_ms();
        let (mut files, mut bytes) = (0, 0);
        for file in &scan.files {
            let gone = || self.on_demand.is_some() && file.attributes & RECALL_ON_DATA_ACCESS != 0;
            let send = match bases.get(&path_key(&file.path)) {
                Some(base) => !matches(base, file),
                None => !gone(),
            };
            if send && now - file.mtime >= SETTLE_MS && !self.map.excludes_local(&file.path) {
                files += 1;
                bytes += file.size;
            }
        }
        self.progress.expect(files, bytes);
        for file in &scan.files {
            self.progress.check()?;
            let key = path_key(&file.path);
            if !seen.insert(key.clone()) {
                continue;
            }
            if self.map.excludes_local(&file.path) {
                // Another folder on this computer syncs it now. Its record
                // stays while the file does: a placeholder is opened from
                // it, and the file is in sync again if this folder gets it
                // back.
                continue;
            }
            let base = bases.get(&key);
            if base.is_none() && self.on_demand.is_some() && file.attributes & RECALL_ON_DATA_ACCESS != 0 {
                // A placeholder whose record is gone (left by an older
                // version) can never be opened, and holds no content: drop
                // it; the server's file is placed again on the next pull.
                if let Err(e) = std::fs::remove_file(local::abs(&self.root, &file.path)) {
                    tracing::warn!("removing the stale placeholder {}: {e}", file.path);
                }
                // Read the feed again from the start so the server's version
                // comes back (versions already here are skipped quickly).
                self.state.set_cursor(0)?;
                self.stats.dirty = true;
                continue;
            }
            if base.is_some_and(|b| matches(b, file)) {
                continue;
            }
            if now - file.mtime < SETTLE_MS {
                self.stats.dirty = true;
                continue;
            }
            let result = self.upload(file, base);
            self.progress.file_done();
            match result {
                Ok(Outcome::Conflict) => conflicted = true,
                Ok(Outcome::Done(_)) => {}
                Err(e) if aborts(&e) => return Err(e),
                Err(e) => {
                    self.stats.dirty = true;
                    self.emit(EventKind::Error, &file.path, format!("{e:#}"));
                }
            }
        }

        if scan.incomplete {
            tracing::warn!("parts of the folder could not be read; not syncing deletions this pass");
            self.stats.dirty = true;
            return Ok(conflicted);
        }
        for (key, base) in &bases {
            if seen.contains(key) {
                continue;
            }
            if self.map.excludes_local(&base.path) || ignore.is_ignored(&base.path, false) {
                // Now another folder's or ignored by `.tideignore`: forget it here, delete nothing.
                self.state.remove(key)?;
                continue;
            }
            let path = self.map.to_remote(&base.path);
            match self.api.delete(&DeleteReq { path, base_version: base.version })? {
                Outcome::Done(_) => {
                    self.state.remove(key)?;
                    self.emit(EventKind::DeletedRemote, &base.path, "");
                }
                Outcome::Conflict => conflicted = true,
            }
        }
        Ok(conflicted)
    }

    fn upload(&mut self, file: &LocalFile, base: Option<&Base>) -> anyhow::Result<Outcome> {
        let key = path_key(&file.path);
        let abs = local::abs(&self.root, &file.path);
        self.progress.file(Step::Reading, &file.path, file.size);
        let progress = self.progress.clone();
        let chunked = local::chunk_file_with(&abs, |n| {
            progress.advance(n, 0);
            progress.check()
        })?;
        if local::stat(&self.root, &file.path) != Some((file.size, file.mtime)) || chunked.size != file.size {
            self.stats.dirty = true; // Changed while we read it.
            return Ok(Outcome::Done(0));
        }
        if let Some(b) = base.filter(|b| b.hash == chunked.hash && b.path == file.path) {
            // Touched, not changed.
            let base = Base { lmtime: file.mtime, size: file.size, ..b.clone() };
            self.state.put(&key, &base)?;
            self.mark_synced(&file.path, &base);
            return Ok(Outcome::Done(b.version));
        }

        let wanted: Vec<String> = {
            let mut seen = HashSet::new();
            chunked.chunks.iter().filter(|(c, _)| seen.insert(c.h.clone())).map(|(c, _)| c.h.clone()).collect()
        };
        let mut missing: HashSet<String> = self.api.missing(wanted)?.into_iter().collect();
        self.progress.file(Step::Uploading, &file.path, file.size);
        if !missing.is_empty() {
            let mut f = File::open(&abs)?;
            for (c, off) in &chunked.chunks {
                if !missing.remove(&c.h) {
                    self.progress.advance(c.n as u64, 0);
                    continue;
                }
                self.progress.check()?;
                let data = local::read_range(&mut f, *off, c.n)?;
                if blake3::hash(&data).to_hex().as_str() != c.h {
                    self.stats.dirty = true;
                    bail!("{} changed while uploading", file.path);
                }
                self.api.put_chunk(&c.h, &data)?;
                self.progress.advance(c.n as u64, c.n as u64);
            }
        }

        let chunks: Vec<_> = chunked.chunks.into_iter().map(|(c, _)| c).collect();
        let req = CommitReq {
            path: self.map.to_remote(&file.path),
            base_version: base.map(|b| b.version),
            size: file.size,
            mtime: file.mtime,
            hash: chunked.hash.clone(),
            chunks: chunks.clone(),
        };
        let outcome = self.api.commit(&req)?;
        if let Outcome::Done(version) = outcome {
            let base = Base {
                path: file.path.clone(),
                version,
                hash: chunked.hash,
                size: file.size,
                lmtime: file.mtime,
                chunks,
            };
            self.state.put(&key, &base)?;
            self.mark_synced(&file.path, &base);
            self.emit(EventKind::Uploaded, &file.path, "");
        }
        Ok(outcome)
    }
}

/// Is the local file as it was when it was last synced?
fn matches(base: &Base, file: &LocalFile) -> bool {
    base.size == file.size && base.lmtime == file.mtime && base.path == file.path
}

/// Does this error end the pass, rather than concern one file?
fn aborts(e: &anyhow::Error) -> bool {
    crate::api::is_offline(e) || is_interrupted(e)
}

fn base_of(remote: &Entry, size: u64, lmtime: i64) -> Base {
    Base {
        path: remote.path.clone(),
        version: remote.version,
        hash: remote.hash.clone(),
        size,
        lmtime,
        chunks: remote.chunks.clone(),
    }
}
