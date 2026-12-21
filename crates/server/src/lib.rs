//! tide server: a content-addressed chunk store, a file index in SQLite and
//! a change feed clients follow with long polling.
//!
//! Layout of the data directory:
//! - `tide.db`: the index (`files`, `history`, `chunks`, `meta`)
//! - `chunks/ab/<hash>`: chunk bodies, named by their BLAKE3
//! - `chunks/tmp/`: uploads being received

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use tide_proto::*;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

pub mod dav;
pub mod share;
mod ts;
mod web;
mod zip;

/// Default replaced versions kept per file (the current one not counted).
pub const HISTORY_VERSIONS: i64 = 10;
/// Default duration a deleted file (all its versions) stays in the trash.
pub const TRASH_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
/// Unreferenced chunks younger than this survive GC: a client may have
/// uploaded them and not committed yet.
pub const CHUNK_GRACE: Duration = Duration::from_secs(24 * 3600);

/// Runtime retention settings for [`Server`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub history_versions: i64,
    pub trash_retention: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { history_versions: HISTORY_VERSIONS, trash_retention: TRASH_RETENTION }
    }
}

/// Summary returned by [`verify_store`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub files_checked: u64,
    pub chunks_checked: u64,
    pub missing_chunks: Vec<String>,
    pub corrupt_chunks: Vec<String>,
}

/// Reads the access token, making one first if the file is not there yet.
/// Returns whether it was made.
pub fn load_or_create_token(path: &Path) -> anyhow::Result<(String, bool)> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            let mut bytes = [0u8; 24];
            let token = getrandom::fill(&mut bytes)
                .map_err(|e| anyhow::anyhow!("getting random bytes: {e}"))
                .map(|()| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
            let written = token.and_then(|t| {
                std::io::Write::write_all(&mut file, format!("{t}\n").as_bytes())?;
                Ok(t)
            });
            if written.is_err() {
                let _ = std::fs::remove_file(path);
            }
            Ok((written.with_context(|| format!("writing a token to {}", path.display()))?, true))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_token(path).map(|t| (t, false)),
        // No right to write there, but the file may well be readable.
        Err(e) => match read_token(path) {
            Ok(t) => Ok((t, false)),
            Err(_) => Err(e).with_context(|| format!("there is no token in {} and none can be made", path.display())),
        },
    }
}

/// Reads the access token from its file.
pub fn read_token(path: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading the token from {}", path.display()))?;
    Ok(text.trim().to_owned())
}

pub struct Server {
    db: Mutex<Connection>,
    chunks_dir: PathBuf,
    token: String,
    /// Value of the web UI's session cookie (derived from the token).
    session: String,
    seq: watch::Sender<i64>,
    nonce: AtomicU64,
    /// WebDAV locks by token. Only touched while holding `db`.
    locks: Mutex<dav::Locks>,
    /// How the TS videos last played are cut, by content hash.
    ts_cuts: Mutex<VecDeque<(String, Arc<Vec<ts::Piece>>)>>,
    /// Active chunked web uploads, keyed by upload ID.
    uploads: Mutex<HashMap<String, web::UploadSession>>,
    history_versions: i64,
    trash_retention: Duration,
}

impl Server {
    pub fn open(data_dir: &Path, token: String) -> anyhow::Result<Arc<Self>> {
        Self::open_with_config(data_dir, token, ServerConfig::default())
    }

    pub fn open_with_config(data_dir: &Path, token: String, config: ServerConfig) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(token.len() >= 16, "the token must be at least 16 characters");
        let history_versions = config.history_versions.max(0);
        let chunks_dir = data_dir.join("chunks");
        std::fs::create_dir_all(chunks_dir.join("tmp"))
            .with_context(|| format!("creating {}", chunks_dir.display()))?;
        // Leftovers of interrupted uploads.
        for entry in std::fs::read_dir(chunks_dir.join("tmp"))? {
            let _ = std::fs::remove_file(entry?.path());
        }
        let conn = open_db(&data_dir.join("tide.db"))?;
        conn.execute(
            "INSERT INTO meta(k, v) VALUES('history_versions', ?1) ON CONFLICT(k) DO UPDATE SET v = ?1",
            [history_versions],
        )?;
        let seq = current_seq(&conn)?;
        Ok(Arc::new(Self {
            db: Mutex::new(conn),
            chunks_dir,
            session: blake3::derive_key("tide web session v1", token.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            token,
            seq: watch::channel(seq).0,
            nonce: AtomicU64::new(0),
            locks: Mutex::default(),
            ts_cuts: Mutex::default(),
            uploads: Mutex::default(),
            history_versions,
            trash_retention: config.trash_retention,
        }))
    }

    pub(crate) fn chunk_path(&self, hash: &str) -> PathBuf {
        self.chunks_dir.join(&hash[..2]).join(hash)
    }

    pub(crate) fn history_versions(&self) -> i64 {
        self.history_versions
    }

    pub(crate) fn trash_days(&self) -> u64 {
        self.trash_retention.as_secs() / (24 * 3600)
    }

    /// Accepts the token as `Authorization: Bearer` (clients) or the session
    /// cookie (the web UI; `SameSite=Strict` keeps other sites from using it).
    fn check(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if let Some(given) = bearer {
            return if same(given, &self.token) { Ok(()) } else { Err(ApiError::Unauthorized) };
        }
        let cookie = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .find_map(|c| c.trim().strip_prefix("tide_session="));
        match cookie {
            Some(c) if same(c, &self.session) => Ok(()),
            _ => Err(ApiError::Unauthorized),
        }
    }

    /// Wakes long polls after a change.
    fn publish(&self, version: i64) {
        self.seq.send_if_modified(|seq| {
            let changed = version > *seq;
            if changed {
                *seq = version;
            }
            changed
        });
    }

    /// Runs `f` on the database on a blocking thread.
    async fn with_db<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&mut Connection) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = this.db.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut conn)
        })
        .await
        .map_err(|e| ApiError::Internal(e.into()))?
    }

    /// Drops versions past [`HISTORY_VERSIONS`], files in the trash longer
    /// than [`TRASH_RETENTION`], and chunks nothing refers to any more.
    /// Returns (chunks removed, bytes freed).
    pub fn gc(&self) -> anyhow::Result<(u64, u64)> {
        let now = now_ms();
        let doomed: Vec<(String, u64)> = {
            let mut conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let tx = conn.transaction()?;
            // `archive` trims as it goes; this catches older data.
            tx.execute(
                "DELETE FROM history WHERE rowid IN (
                     SELECT rowid FROM (
                         SELECT rowid, row_number() OVER (PARTITION BY path ORDER BY version DESC) AS n
                         FROM history)
                     WHERE n > ?1)",
                [self.history_versions],
            )?;
            // Deleted files whose deletion (their last archived version) is old.
            tx.execute(
                "DELETE FROM history WHERE path IN (
                     SELECT f.path FROM files f JOIN history h ON h.path = f.path
                     WHERE f.deleted = 1
                     GROUP BY f.path HAVING max(h.replaced_at) < ?1)",
                [now - self.trash_retention.as_millis() as i64],
            )?;
            let mut live = HashSet::new();
            for table in ["SELECT chunks FROM files WHERE deleted = 0", "SELECT chunks FROM history"] {
                let mut stmt = tx.prepare(table)?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let text: String = row.get(0)?;
                    for c in serde_json::from_str::<Vec<ChunkRef>>(&text)? {
                        live.insert(c.h);
                    }
                }
            }
            let mut doomed = Vec::new();
            {
                let mut stmt = tx.prepare("SELECT hash, size FROM chunks WHERE created < ?1")?;
                let mut rows = stmt.query([now - CHUNK_GRACE.as_millis() as i64])?;
                while let Some(row) = rows.next()? {
                    let hash: String = row.get(0)?;
                    if !live.contains(&hash) {
                        doomed.push((hash, row.get::<_, i64>(1)? as u64));
                    }
                }
            }
            {
                let mut del = tx.prepare("DELETE FROM chunks WHERE hash = ?1")?;
                for (hash, _) in &doomed {
                    del.execute([hash])?;
                }
            }
            tx.commit()?;
            doomed
        };
        let mut bytes = 0;
        for (hash, size) in &doomed {
            if std::fs::remove_file(self.chunk_path(hash)).is_ok() {
                bytes += size;
            }
        }
        // Drop abandoned chunked uploads older than CHUNK_GRACE.
        let cutoff = now - CHUNK_GRACE.as_millis() as i64;
        let stale: Vec<PathBuf> = {
            let mut ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
            let mut stale = Vec::new();
            ups.retain(|_, u| {
                if u.touched < cutoff {
                    stale.push(u.tmp.clone());
                    false
                } else {
                    true
                }
            });
            stale
        };
        for p in stale {
            let _ = std::fs::remove_file(p);
        }
        Ok((doomed.len() as u64, bytes))
    }
}

/// Exports all live files from `data_dir` as plain files into `dest`.
/// Safe to run offline or while the server is running (read-only access to DB & chunks).
pub fn export_files(data_dir: &Path, dest: &Path) -> anyhow::Result<(u64, u64)> {
    let db_path = data_dir.join("tide.db");
    anyhow::ensure!(db_path.exists(), "database not found at {}", db_path.display());
    let conn = open_db(&db_path)?;
    let chunks_dir = data_dir.join("chunks");
    std::fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;

    let mut stmt = conn.prepare(&format!("SELECT {ENTRY_COLS} FROM files WHERE deleted = 0 ORDER BY path"))?;
    let entries = stmt.query_map([], row_entry)?.collect::<Result<Vec<_>, _>>()?;
    let (mut files, mut bytes) = (0u64, 0u64);
    for entry in entries {
        anyhow::ensure!(valid_path(&entry.path), "refusing unsafe path in index: {}", entry.path);
        let mut target = dest.to_path_buf();
        for part in entry.path.split('/') {
            target.push(part);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut out = std::fs::File::create(&target).with_context(|| format!("creating {}", target.display()))?;
        let mut hasher = blake3::Hasher::new();
        for c in &entry.chunks {
            let cp = chunks_dir.join(&c.h[..2]).join(&c.h);
            let data = std::fs::read(&cp).with_context(|| format!("reading chunk {} for {}", c.h, entry.path))?;
            hasher.update(&data);
            out.write_all(&data).with_context(|| format!("writing {}", target.display()))?;
        }
        anyhow::ensure!(
            hasher.finalize().to_hex().as_str() == entry.hash,
            "checksum mismatch while exporting {}",
            entry.path
        );
        if entry.mtime > 0 {
            let ts = UNIX_EPOCH + Duration::from_millis(entry.mtime as u64);
            let _ = out.set_modified(ts);
        }
        files += 1;
        bytes += entry.size;
    }
    Ok((files, bytes))
}

/// Checks that every chunk referenced by live files, history, and the chunk
/// index exists on disk and matches its BLAKE3 hash.
pub fn verify_store(data_dir: &Path) -> anyhow::Result<VerifyReport> {
    let db_path = data_dir.join("tide.db");
    anyhow::ensure!(db_path.exists(), "database not found at {}", db_path.display());
    let conn = open_db(&db_path)?;
    let chunks_dir = data_dir.join("chunks");

    let mut needed = HashSet::new();
    let files_checked: u64 = conn.query_row("SELECT count(*) FROM files WHERE deleted = 0", [], |r| r.get::<_, i64>(0))? as u64;
    for sql in ["SELECT chunks FROM files WHERE deleted = 0", "SELECT chunks FROM history"] {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let text: String = row.get(0)?;
            for c in serde_json::from_str::<Vec<ChunkRef>>(&text)? {
                needed.insert(c.h);
            }
        }
    }
    let mut stmt = conn.prepare("SELECT hash FROM chunks")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        needed.insert(row?);
    }

    let mut report = VerifyReport { files_checked, ..Default::default() };
    let mut hashes: Vec<String> = needed.into_iter().collect();
    hashes.sort();
    for hash in hashes {
        report.chunks_checked += 1;
        if !is_hash(&hash) {
            report.corrupt_chunks.push(hash);
            continue;
        }
        let path = chunks_dir.join(&hash[..2]).join(&hash);
        match std::fs::read(&path) {
            Ok(data) => {
                if blake3::hash(&data).to_hex().as_str() != hash {
                    report.corrupt_chunks.push(hash);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => report.missing_chunks.push(hash),
            Err(e) => return Err(e).with_context(|| format!("reading chunk {}", path.display())),
        }
    }
    Ok(report)
}

/// Creates a consistent online hot backup of `tide.db` using SQLite `VACUUM INTO`.
/// Safe to run while `tide-server` is serving traffic.
pub fn backup_db(data_dir: &Path, dest: &Path) -> anyhow::Result<()> {
    let db_path = data_dir.join("tide.db");
    anyhow::ensure!(db_path.exists(), "database not found at {}", db_path.display());
    anyhow::ensure!(!dest.exists(), "backup destination already exists: {}", dest.display());
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let conn = open_db(&db_path)?;
    let dest_str = dest.to_str().context("backup path must be valid UTF-8")?;
    conn.execute("VACUUM INTO ?1", [dest_str])
        .with_context(|| format!("backing up database to {}", dest.display()))?;
    Ok(())
}

/// Compares in constant time.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.iter().zip(b).fold(a.len() ^ b.len(), |acc, (x, y)| acc | (x ^ y) as usize) == 0
}

fn open_db(path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS files(
            key TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            version INTEGER NOT NULL,
            deleted INTEGER NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            hash TEXT NOT NULL,
            chunks TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS files_version ON files(version);
         CREATE TABLE IF NOT EXISTS history(
            path TEXT NOT NULL,
            version INTEGER NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            hash TEXT NOT NULL,
            chunks TEXT NOT NULL,
            replaced_at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS history_path ON history(path);
         CREATE TABLE IF NOT EXISTS chunks(
            hash TEXT PRIMARY KEY,
            size INTEGER NOT NULL,
            created INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS dav_dirs(
            key TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            created INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS dav_passwords(
            name TEXT PRIMARY KEY,
            hash TEXT NOT NULL,
            dir TEXT NOT NULL,
            read_only INTEGER NOT NULL,
            created INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS shares(
            id TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            is_dir INTEGER NOT NULL,
            password_hash TEXT,
            expires_at INTEGER,
            created_at INTEGER NOT NULL,
            downloads INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);
         INSERT OR IGNORE INTO meta VALUES('seq', 0);",
    )?;
    Ok(conn)
}

fn current_seq(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT v FROM meta WHERE k = 'seq'", [], |r| r.get(0))
}

fn next_seq(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("UPDATE meta SET v = v + 1 WHERE k = 'seq' RETURNING v", [], |r| r.get(0))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

const ENTRY_COLS: &str = "path, version, deleted, size, mtime, hash, chunks";

fn row_entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    let chunks: String = row.get(6)?;
    Ok(Entry {
        path: row.get(0)?,
        version: row.get(1)?,
        deleted: row.get(2)?,
        size: row.get::<_, i64>(3)? as u64,
        mtime: row.get(4)?,
        hash: row.get(5)?,
        chunks: serde_json::from_str(&chunks).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, e.into())
        })?,
    })
}

fn entry_by_key(conn: &Connection, key: &str) -> rusqlite::Result<Option<Entry>> {
    conn.query_row(&format!("SELECT {ENTRY_COLS} FROM files WHERE key = ?1"), [key], row_entry)
        .optional()
}

fn archive(conn: &Connection, old: &Entry) -> rusqlite::Result<()> {
    if old.deleted {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO history(path, version, size, mtime, hash, chunks, replaced_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            old.path,
            old.version,
            old.size as i64,
            old.mtime,
            old.hash,
            serde_json::to_string(&old.chunks).unwrap_or_default(),
            now_ms()
        ],
    )?;
    let keep: i64 = conn
        .query_row("SELECT v FROM meta WHERE k = 'history_versions'", [], |r| r.get(0))
        .optional()?
        .unwrap_or(HISTORY_VERSIONS);
    conn.execute(
        "DELETE FROM history WHERE path = ?1 AND version NOT IN (
             SELECT version FROM history WHERE path = ?1 ORDER BY version DESC LIMIT ?2)",
        params![old.path, keep],
    )?;
    Ok(())
}

pub enum ApiError {
    Unauthorized,
    BadRequest(String),
    Conflict(Option<Entry>),
    Status(StatusCode, &'static str),
    Internal(anyhow::Error),
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let err = |status: StatusCode, msg: String| (status, Json(ErrorResp { error: msg })).into_response();
        match self {
            ApiError::Unauthorized => err(StatusCode::UNAUTHORIZED, "bad token".into()),
            ApiError::BadRequest(m) => err(StatusCode::BAD_REQUEST, m),
            ApiError::Conflict(current) => (StatusCode::CONFLICT, Json(ConflictResp { current })).into_response(),
            ApiError::Status(code, m) => err(code, m.into()),
            ApiError::Internal(e) => {
                tracing::error!("{e:#}");
                err(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
            }
        }
    }
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route("/api/ping", get(ping))
        .route("/api/changes", get(changes))
        .route("/api/chunks/missing", post(missing))
        .route("/api/chunks/{hash}", put(put_chunk).get(get_chunk))
        .route("/api/commit", post(commit))
        .route("/api/delete", post(delete))
        .merge(web::routes())
        .merge(share::routes())
        .merge(dav::routes())
        // Commit bodies list every chunk of a file: ~80 bytes per MiB.
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(server)
}

async fn ping(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<PingResp>> {
    s.check(&headers)?;
    Ok(Json(PingResp {
        protocol: PROTOCOL,
        server: env!("CARGO_PKG_VERSION").into(),
        seq: *s.seq.borrow(),
    }))
}

#[derive(Deserialize)]
struct ChangesQuery {
    since: i64,
    limit: Option<u32>,
    wait: Option<u64>,
}

async fn changes(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Query(q): Query<ChangesQuery>,
) -> ApiResult<Json<ChangesResp>> {
    s.check(&headers)?;
    let limit = q.limit.unwrap_or(500).clamp(1, 2000) as i64;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(55));
    // Subscribe before reading so a commit in between still wakes us.
    let mut rx = s.seq.subscribe();
    loop {
        let since = q.since;
        let (mut entries, seq) = s
            .with_db(move |conn| {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {ENTRY_COLS} FROM files WHERE version > ?1 ORDER BY version LIMIT ?2"
                ))?;
                let entries = stmt
                    .query_map(params![since, limit + 1], row_entry)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((entries, current_seq(conn)?))
            })
            .await?;
        let more = entries.len() as i64 > limit;
        entries.truncate(limit as usize);
        if !entries.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(Json(ChangesResp { entries, seq, more }));
        }
        match tokio::time::timeout_at(deadline, rx.changed()).await {
            Ok(Ok(())) => continue,
            _ => return Ok(Json(ChangesResp { entries, seq, more })),
        }
    }
}

async fn missing(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<MissingReq>,
) -> ApiResult<Json<MissingResp>> {
    s.check(&headers)?;
    if req.hashes.len() > 100_000 || !req.hashes.iter().all(|h| is_hash(h)) {
        return Err(ApiError::BadRequest("bad hash list".into()));
    }
    s.with_db(move |conn| {
        let mut stmt = conn.prepare_cached("SELECT 1 FROM chunks WHERE hash = ?1")?;
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for h in req.hashes {
            if seen.insert(h.clone()) && !stmt.exists([&h])? {
                missing.push(h);
            }
        }
        Ok(Json(MissingResp { missing }))
    })
    .await
}

async fn put_chunk(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
    body: Body,
) -> ApiResult<StatusCode> {
    s.check(&headers)?;
    if !is_hash(&hash) {
        return Err(ApiError::BadRequest("bad hash".into()));
    }
    let h = hash.clone();
    if s.with_db(move |conn| Ok(conn.prepare_cached("SELECT 1 FROM chunks WHERE hash = ?1")?.exists([&h])?)).await? {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Stream to a temporary file while hashing; nothing is held in memory.
    let tmp = s.chunks_dir.join("tmp").join(format!("{hash}.{}", s.nonce.fetch_add(1, Ordering::Relaxed)));
    let result = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut hasher = blake3::Hasher::new();
        let mut size: u64 = 0;
        let mut stream = body.into_data_stream();
        while let Some(frame) = stream.next().await {
            let bytes = frame.map_err(|e| ApiError::BadRequest(format!("upload interrupted: {e}")))?;
            size += bytes.len() as u64;
            if size > CHUNK_MAX as u64 {
                return Err(ApiError::BadRequest("chunk too large".into()));
            }
            hasher.update(&bytes);
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        drop(file);
        if hasher.finalize().to_hex().as_str() != hash {
            return Err(ApiError::BadRequest("chunk does not match its hash".into()));
        }
        let dest = s.chunk_path(&hash);
        tokio::fs::create_dir_all(dest.parent().unwrap()).await?;
        tokio::fs::rename(&tmp, &dest).await?;
        Ok(size)
    }
    .await;
    let size = match result {
        Ok(size) => size,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    };
    s.with_db(move |conn| {
        conn.execute(
            "INSERT OR IGNORE INTO chunks(hash, size, created) VALUES (?1, ?2, ?3)",
            params![hash, size as i64, now_ms()],
        )?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::CREATED)
}

async fn get_chunk(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(hash): UrlPath<String>,
) -> ApiResult<Response> {
    s.check(&headers)?;
    if !is_hash(&hash) {
        return Err(ApiError::BadRequest("bad hash".into()));
    }
    let file = match tokio::fs::File::open(s.chunk_path(&hash)).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata().await?.len();
    let body = Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file, 64 * 1024));
    Ok(([(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_LENGTH, len.to_string())], body)
        .into_response())
}

async fn commit(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<CommitReq>,
) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    let version = s.with_db(move |conn| commit_entry(conn, &req, false)).await?;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

/// Makes `req.path` the file `req` describes. Unless `force`, the file must
/// still be at `req.base_version` (else: 409 with what it is now). Forced
/// commits (web uploads, restores) replace whatever is there; the replaced
/// version stays in the history either way.
pub(crate) fn commit_entry(conn: &mut Connection, req: &CommitReq, force: bool) -> ApiResult<i64> {
    let tx = conn.transaction()?;
    let version = commit_in(&tx, req, force)?;
    tx.commit()?;
    Ok(version)
}

/// [`commit_entry`] inside the caller's transaction.
pub(crate) fn commit_in(tx: &Connection, req: &CommitReq, force: bool) -> ApiResult<i64> {
    if !valid_path(&req.path) {
        return Err(ApiError::BadRequest(format!("path not allowed: {}", req.path)));
    }
    if !is_hash(&req.hash)
        || !req.chunks.iter().all(|c| is_hash(&c.h) && c.n > 0 && c.n <= CHUNK_MAX)
        || req.chunks.iter().map(|c| c.n as u64).sum::<u64>() != req.size
    {
        return Err(ApiError::BadRequest("bad chunk list".into()));
    }
    {
        let mut stmt = tx.prepare_cached("SELECT 1 FROM chunks WHERE hash = ?1")?;
        for c in &req.chunks {
            if !stmt.exists([&c.h])? {
                return Err(ApiError::BadRequest(format!("missing chunk {}", c.h)));
            }
        }
    }
    let key = path_key(&req.path);
    let current = entry_by_key(tx, &key)?;
    match &current {
        Some(e) if !e.deleted => {
            if e.hash == req.hash && e.path == req.path {
                return Ok(e.version); // Same content: nothing to do.
            }
            if !force && req.base_version != Some(e.version) {
                return Err(ApiError::Conflict(current));
            }
        }
        Some(e) => {
            // A deleted file: a new file (no base) or one made from the
            // deletion may take its place; an edit of an older version
            // conflicts with the deletion.
            if !force && req.base_version.is_some_and(|b| b != e.version) {
                return Err(ApiError::Conflict(current));
            }
        }
        None => {}
    }
    if let Some(old) = &current {
        archive(tx, old)?;
    }
    let version = next_seq(tx)?;
    tx.execute(
        "INSERT INTO files(key, path, version, deleted, size, mtime, hash, chunks)
         VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7)
         ON CONFLICT(key) DO UPDATE SET path = ?2, version = ?3, deleted = 0,
            size = ?4, mtime = ?5, hash = ?6, chunks = ?7",
        params![
            key,
            req.path,
            version,
            req.size as i64,
            req.mtime,
            req.hash,
            serde_json::to_string(&req.chunks).unwrap_or_default()
        ],
    )?;
    dav::forget_empty_parents(tx, &key)?;
    Ok(version)
}

/// Marks a live file deleted (keeping it in the history); returns the new
/// version.
pub(crate) fn tombstone(tx: &Connection, current: &Entry) -> ApiResult<i64> {
    archive(tx, current)?;
    let version = next_seq(tx)?;
    tx.execute(
        "UPDATE files SET version = ?2, deleted = 1, size = 0, hash = '', chunks = '[]' WHERE key = ?1",
        params![path_key(&current.path), version],
    )?;
    Ok(version)
}

async fn delete(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<DeleteReq>,
) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    if !valid_path(&req.path) {
        return Err(ApiError::BadRequest(format!("path not allowed: {}", req.path)));
    }
    let version = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let key = path_key(&req.path);
            let current = entry_by_key(&tx, &key)?;
            let Some(cur) = &current else {
                return Ok(current_seq(&tx)?); // Never existed: already gone.
            };
            if cur.deleted {
                return Ok(cur.version);
            }
            if cur.version != req.base_version {
                return Err(ApiError::Conflict(current));
            }
            let version = tombstone(&tx, cur)?;
            tx.commit()?;
            Ok(version)
        })
        .await?;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(server: &Server, path: &str, n: usize) -> i64 {
        let req = CommitReq {
            path: path.into(),
            base_version: None,
            size: 0,
            mtime: n as i64,
            hash: format!("{n:064x}"),
            chunks: Vec::new(),
        };
        commit_entry(&mut server.db.lock().unwrap(), &req, true).ok().unwrap()
    }

    fn versions(server: &Server, path: &str) -> Vec<i64> {
        let conn = server.db.lock().unwrap();
        let mut stmt = conn.prepare("SELECT version FROM history WHERE path = ?1 ORDER BY version DESC").unwrap();
        stmt.query_map([path], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    #[test]
    fn a_token_is_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let (token, made) = load_or_create_token(&path).unwrap();
        assert!(made);
        assert_eq!(token.len(), 48);
        assert_eq!(load_or_create_token(&path).unwrap(), (token, false));
        assert!(load_or_create_token(&dir.path().join("missing/token")).is_err());
    }

    #[test]
    fn keeps_the_last_versions_and_empties_the_trash() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::open(dir.path(), "0123456789abcdef".into()).unwrap();

        let made: Vec<i64> = (1..=15).map(|n| edit(&server, "a.txt", n)).collect();
        // The current version is in `files`; the ten before it in the history.
        let kept = versions(&server, "a.txt");
        assert_eq!(kept, made[4..14].iter().rev().copied().collect::<Vec<_>>());

        // Data from before the limit is trimmed by gc.
        {
            let conn = server.db.lock().unwrap();
            for v in 100..105 {
                conn.execute(
                    "INSERT INTO history(path, version, size, mtime, hash, chunks, replaced_at) VALUES ('b.txt', ?1, 0, 0, '', '[]', 0)",
                    [v],
                )
                .unwrap();
            }
            for v in 200..215 {
                conn.execute(
                    "INSERT INTO history(path, version, size, mtime, hash, chunks, replaced_at) VALUES ('c.txt', ?1, 0, 0, '', '[]', ?2)",
                    params![v, now_ms()],
                )
                .unwrap();
            }
        }
        edit(&server, "c.txt", 1);
        server.gc().unwrap();
        assert_eq!(versions(&server, "c.txt").len(), 10);
        assert_eq!(versions(&server, "a.txt"), kept);

        // A deleted file stays in the trash for a while, then goes.
        {
            let conn = server.db.lock().unwrap();
            let cur = entry_by_key(&conn, &path_key("a.txt")).unwrap().unwrap();
            tombstone(&conn, &cur).ok().unwrap();
        }
        server.gc().unwrap();
        assert_eq!(versions(&server, "a.txt").len(), 10);
        server.db.lock().unwrap().execute("UPDATE history SET replaced_at = 0 WHERE path = 'a.txt'", []).unwrap();
        server.gc().unwrap();
        assert!(versions(&server, "a.txt").is_empty());
        assert_eq!(versions(&server, "c.txt").len(), 10);
    }
}
