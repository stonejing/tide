//! tide server: a content-addressed chunk store, a file index in SQLite and
//! a change feed clients follow with long polling.
//!
//! Layout of the data directory:
//! - `tide.db`: the index (`files`, `history`, `chunks`, `meta`)
//! - `chunks/ab/<hash>`: chunk bodies, named by their BLAKE3
//! - `chunks/tmp/`: uploads being received

use std::collections::HashSet;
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

mod web;

/// How long replaced versions (and their chunks) are kept.
pub const HISTORY_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
/// Unreferenced chunks younger than this survive GC: a client may have
/// uploaded them and not committed yet.
pub const CHUNK_GRACE: Duration = Duration::from_secs(24 * 3600);

pub struct Server {
    db: Mutex<Connection>,
    chunks_dir: PathBuf,
    token: String,
    /// Value of the web UI's session cookie (derived from the token).
    session: String,
    seq: watch::Sender<i64>,
    nonce: AtomicU64,
}

impl Server {
    pub fn open(data_dir: &Path, token: String) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(token.len() >= 16, "the token must be at least 16 characters");
        let chunks_dir = data_dir.join("chunks");
        std::fs::create_dir_all(chunks_dir.join("tmp"))
            .with_context(|| format!("creating {}", chunks_dir.display()))?;
        // Leftovers of interrupted uploads.
        for entry in std::fs::read_dir(chunks_dir.join("tmp"))? {
            let _ = std::fs::remove_file(entry?.path());
        }
        let conn = open_db(&data_dir.join("tide.db"))?;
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
        }))
    }

    fn chunk_path(&self, hash: &str) -> PathBuf {
        self.chunks_dir.join(&hash[..2]).join(hash)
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

    /// Drops replaced versions past retention and chunks nothing refers to.
    /// Returns (chunks removed, bytes freed).
    pub fn gc(&self) -> anyhow::Result<(u64, u64)> {
        let now = now_ms();
        let doomed: Vec<(String, u64)> = {
            let mut conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM history WHERE replaced_at < ?1",
                [now - HISTORY_RETENTION.as_millis() as i64],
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
        Ok((doomed.len() as u64, bytes))
    }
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
    Ok(())
}

pub enum ApiError {
    Unauthorized,
    BadRequest(String),
    Conflict(Option<Entry>),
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
    if !valid_path(&req.path) {
        return Err(ApiError::BadRequest(format!("path not allowed: {}", req.path)));
    }
    if !is_hash(&req.hash)
        || !req.chunks.iter().all(|c| is_hash(&c.h) && c.n > 0 && c.n <= CHUNK_MAX)
        || req.chunks.iter().map(|c| c.n as u64).sum::<u64>() != req.size
    {
        return Err(ApiError::BadRequest("bad chunk list".into()));
    }
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached("SELECT 1 FROM chunks WHERE hash = ?1")?;
        for c in &req.chunks {
            if !stmt.exists([&c.h])? {
                return Err(ApiError::BadRequest(format!("missing chunk {}", c.h)));
            }
        }
    }
    let key = path_key(&req.path);
    let current = entry_by_key(&tx, &key)?;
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
        archive(&tx, old)?;
    }
    let version = next_seq(&tx)?;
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
    tx.commit()?;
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
