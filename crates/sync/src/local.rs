//! The local side: scanning the folder, cutting files into chunks, writing
//! downloaded files atomically.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::Context;
use tide_proto::{CHUNK_AVG, CHUNK_MAX, CHUNK_MIN, ChunkRef, valid_path};

/// Prefix of the temporary files downloads are written to.
pub const TMP_PREFIX: &str = ".tide-tmp-";
/// Optional per-folder ignore file (gitignore-style patterns).
pub const IGNORE_FILE: &str = ".tideignore";

#[derive(Clone, Debug)]
struct IgnoreRule {
    pattern: String,
    negated: bool,
    dir_only: bool,
    path_match: bool,
}

/// Custom ignore patterns loaded from `.tideignore` in the sync root.
#[derive(Clone, Debug, Default)]
pub struct IgnoreRules {
    rules: Vec<IgnoreRule>,
}

impl IgnoreRules {
    /// Loads `.tideignore` from `root`, if present.
    pub fn load(root: &Path) -> Self {
        match fs::read_to_string(root.join(IGNORE_FILE)) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r.trim()),
                None => (false, line),
            };
            if rest.is_empty() {
                continue;
            }
            let dir_only = rest.ends_with('/');
            let rest = rest.trim_end_matches('/');
            let (anchored, rest) = match rest.strip_prefix('/') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            if rest.is_empty() {
                continue;
            }
            let path_match = anchored || rest.contains('/');
            rules.push(IgnoreRule {
                pattern: rest.to_lowercase(),
                negated,
                dir_only,
                path_match,
            });
        }
        Self { rules }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Evaluates `.tideignore` rules for a single relative `/`-separated path.
    fn matches_one(&self, rel_lower: &str, is_dir: bool) -> bool {
        let name = rel_lower.rsplit('/').next().unwrap_or(rel_lower);
        let mut matched = false;
        for r in &self.rules {
            if r.dir_only && !is_dir {
                continue;
            }
            let hit = if r.path_match {
                glob_match(&r.pattern, rel_lower)
            } else {
                glob_match(&r.pattern, name)
            };
            if hit {
                matched = !r.negated;
            }
        }
        matched
    }

    /// Returns whether `rel` (relative, `/`-separated) is ignored by `.tideignore`
    /// (including when any ancestor directory is ignored).
    pub fn is_ignored(&self, rel: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() || rel.is_empty() {
            return false;
        }
        let lower = rel.replace('\\', "/").to_lowercase();
        let lower = lower.trim_matches('/');
        // If any parent directory is ignored, everything beneath it is ignored.
        for (idx, ch) in lower.char_indices() {
            if ch == '/' && self.matches_one(&lower[..idx], true) {
                return true;
            }
        }
        self.matches_one(lower, is_dir)
    }
}

/// Glob matching supporting `*` (non-`/`), `?` (single non-`/`), and `**` (any).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_rec(&p, &t)
}

fn glob_rec(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0, 0);
    while pi < p.len() {
        if pi + 1 < p.len() && p[pi] == '*' && p[pi + 1] == '*' {
            // Collapse consecutive `*` and optional following `/`.
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            if pi < p.len() && p[pi] == '/' {
                // `**/` matches zero or more leading path segments.
                if glob_rec(&p[pi + 1..], &t[ti..]) {
                    return true;
                }
                while ti < t.len() {
                    if t[ti] == '/' && glob_rec(&p[pi + 1..], &t[ti + 1..]) {
                        return true;
                    }
                    ti += 1;
                }
                return false;
            }
            if pi == p.len() {
                return true;
            }
            for k in ti..=t.len() {
                if glob_rec(&p[pi..], &t[k..]) {
                    return true;
                }
            }
            return false;
        }
        if p[pi] == '*' {
            pi += 1;
            let mut k = ti;
            loop {
                if glob_rec(&p[pi..], &t[k..]) {
                    return true;
                }
                if k >= t.len() || t[k] == '/' {
                    return false;
                }
                k += 1;
            }
        }
        if ti >= t.len() {
            return false;
        }
        if p[pi] == '?' {
            if t[ti] == '/' {
                return false;
            }
            pi += 1;
            ti += 1;
        } else if p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else {
            return false;
        }
    }
    ti == t.len()
}

#[derive(Clone, Debug)]
pub struct LocalFile {
    /// Relative, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Unix milliseconds.
    pub mtime: i64,
    /// The file's attributes on Windows (`FILE_ATTRIBUTE_*`); 0 elsewhere.
    pub attributes: u32,
}

#[cfg(windows)]
fn attributes(meta: &fs::Metadata) -> u32 {
    std::os::windows::fs::MetadataExt::file_attributes(meta)
}

#[cfg(not(windows))]
fn attributes(_: &fs::Metadata) -> u32 {
    0
}

pub struct Scan {
    pub files: Vec<LocalFile>,
    /// Directories below the root, relative and `/`-separated.
    pub dirs: Vec<String>,
    /// Paths that exist but cannot be synced (a name the server refuses).
    pub skipped: Vec<String>,
    /// Whether some directory or file could not be read. A pass then must
    /// not take missing files for deleted ones.
    pub incomplete: bool,
}

/// Names never synced: our temporaries, Office lock files, shell droppings.
pub fn ignored(name: &str) -> bool {
    name.starts_with(TMP_PREFIX)
        || name.starts_with("~$")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db")
        || name == ".DS_Store"
        || name.ends_with(".tmp")
        || name.ends_with(".crdownload")
        || name.ends_with(".partial")
}

pub fn abs(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    p.extend(rel.split('/'));
    p
}

pub fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn stat(root: &Path, rel: &str) -> Option<(u64, i64)> {
    let meta = fs::symlink_metadata(abs(root, rel)).ok()?;
    meta.is_file().then(|| (meta.len(), mtime_ms(&meta)))
}

pub fn scan(root: &Path) -> anyhow::Result<Scan> {
    let ignore = IgnoreRules::load(root);
    scan_with_ignore(root, &ignore)
}

pub fn scan_with_ignore(root: &Path, ignore: &IgnoreRules) -> anyhow::Result<Scan> {
    let mut out = Scan { files: Vec::new(), dirs: Vec::new(), skipped: Vec::new(), incomplete: false };
    let walker = walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_name().to_str().is_some_and(ignored) {
                return false;
            }
            if !ignore.is_empty()
                && let Ok(rel) = e.path().strip_prefix(root)
                && let Some(rel_str) = rel.to_str()
            {
                let rel_slash = rel_str.replace('\\', "/");
                if ignore.is_ignored(&rel_slash, e.file_type().is_dir()) {
                    return false;
                }
            }
            true
        });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("scan: {e}");
                out.incomplete = true;
                continue;
            }
        };
        let is_dir = entry.file_type().is_dir();
        if entry.depth() == 0 || !(is_dir || entry.file_type().is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else { continue };
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        let Some(parts) = parts else {
            if is_dir {
                continue;
            }
            out.skipped.push(rel.to_string_lossy().into_owned());
            continue;
        };
        let rel = parts.join("/");
        if is_dir {
            out.dirs.push(rel);
            continue;
        }
        if !valid_path(&rel) {
            out.skipped.push(rel);
            continue;
        }
        match entry.metadata() {
            Ok(meta) => out.files.push(LocalFile {
                path: rel,
                size: meta.len(),
                mtime: mtime_ms(&meta),
                attributes: attributes(&meta),
            }),
            Err(e) => {
                tracing::warn!("scan: {rel}: {e}");
                out.incomplete = true;
            }
        }
    }
    Ok(out)
}

/// A file cut into content-defined chunks.
pub struct Chunked {
    pub hash: String,
    pub size: u64,
    /// Each chunk with its offset in the file.
    pub chunks: Vec<(ChunkRef, u64)>,
}

pub fn chunk_file(path: &Path) -> anyhow::Result<Chunked> {
    chunk_file_with(path, |_| Ok(()))
}

/// `each` hears the size of every chunk read; its error ends the reading.
pub fn chunk_file_with(path: &Path, mut each: impl FnMut(u64) -> anyhow::Result<()>) -> anyhow::Result<Chunked> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut whole = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut size = 0;
    for chunk in fastcdc::v2020::StreamCDC::new(file, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX) {
        let chunk = chunk.with_context(|| format!("reading {}", path.display()))?;
        whole.update(&chunk.data);
        size += chunk.length as u64;
        chunks.push((
            ChunkRef { h: blake3::hash(&chunk.data).to_hex().to_string(), n: chunk.length as u32 },
            chunk.offset,
        ));
        each(chunk.length as u64)?;
    }
    Ok(Chunked { hash: whole.finalize().to_hex().to_string(), size, chunks })
}

pub fn read_range(file: &mut File, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; len as usize];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// A file being written next to its destination, renamed into place when
/// complete so readers never see half a file.
pub struct AtomicWrite {
    tmp: PathBuf,
    dest: PathBuf,
    file: Option<File>,
    pub hasher: blake3::Hasher,
}

static NONCE: AtomicU64 = AtomicU64::new(0);

impl AtomicWrite {
    pub fn create(dest: PathBuf) -> anyhow::Result<Self> {
        let dir = dest.parent().context("destination has no parent")?;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let tmp = dir.join(format!(
            "{TMP_PREFIX}{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        Ok(Self { tmp, dest, file: Some(file), hasher: blake3::Hasher::new() })
    }

    pub fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.hasher.update(data);
        self.file.as_mut().expect("written after finish").write_all(data)
    }

    /// Sets the mtime and moves the file into place, replacing what is there.
    pub fn finish(mut self, mtime_ms: i64) -> anyhow::Result<()> {
        let file = self.file.take().expect("finished twice");
        file.sync_all()?;
        let t = filetime::FileTime::from_unix_time(mtime_ms.div_euclid(1000), (mtime_ms.rem_euclid(1000) * 1_000_000) as u32);
        filetime::set_file_handle_times(&file, None, Some(t))?;
        drop(file);
        fs::rename(&self.tmp, &self.dest)
            .with_context(|| format!("replacing {} (is it open in another program?)", self.dest.display()))?;
        Ok(())
    }
}

impl Drop for AtomicWrite {
    fn drop(&mut self) {
        // Abandoned before `finish` (after it, the file was renamed away).
        self.file.take();
        let _ = fs::remove_file(&self.tmp);
    }
}

/// Moves a file to the recycle bin (or deletes it where there is none), then
/// removes the directories it leaves empty, up to `root`.
pub fn remove(root: &Path, rel: &str, use_trash: bool) -> anyhow::Result<()> {
    let path = abs(root, rel);
    // A placeholder whose content never came down has nothing worth keeping
    // here (the server keeps history), and the recycle bin is outside the
    // sync root where it could never be opened.
    // FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_OFFLINE
    let dehydrated = fs::symlink_metadata(&path).is_ok_and(|m| attributes(&m) & 0x40_1000 != 0);
    let use_trash = use_trash && !dehydrated;
    if path.exists() && !(use_trash && trash::delete(&path).is_ok()) {
        fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
    }
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
    Ok(())
}

/// `dir/report.docx` -> `dir/report (conflict PC 2026-12-02 153012).docx`.
pub fn conflict_name(rel: &str, device: &str) -> String {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H%M%S");
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let device: String = device.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
    format!("{dir}{stem} (conflict {device} {stamp}){ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names() {
        let n = conflict_name("a/b/report.docx", "PC-1");
        assert!(n.starts_with("a/b/report (conflict PC-1 "), "{n}");
        assert!(n.ends_with(").docx"));
        assert!(valid_path(&n), "{n}");
        let n = conflict_name(".env", "x");
        assert!(n.starts_with(".env (conflict x "), "{n}");
    }

    #[test]
    fn chunks_cover_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        fs::write(&path, &data).unwrap();
        let c = chunk_file(&path).unwrap();
        assert_eq!(c.size, data.len() as u64);
        assert_eq!(c.hash, blake3::hash(&data).to_hex().as_str());
        assert!(c.chunks.len() > 1);
        let mut off = 0;
        for (r, o) in &c.chunks {
            assert_eq!(*o, off);
            assert_eq!(r.h, blake3::hash(&data[off as usize..(off + r.n as u64) as usize]).to_hex().as_str());
            off += r.n as u64;
        }
        assert_eq!(off, c.size);
    }
}
