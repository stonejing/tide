//! The web UI: a single embedded page, and the endpoints it uses beyond the
//! sync API (browse, download, upload, delete, history, trash).

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tide_proto::*;
use tokio::io::AsyncWriteExt;

use crate::{ApiError, ApiResult, ENTRY_COLS, Server, commit_entry, entry_by_key, now_ms, row_entry, same, tombstone};

const INDEX: &str = include_str!("../web/index.html");
const SESSION_AGE: u64 = 30 * 24 * 3600;

pub(crate) fn routes() -> Router<Arc<Server>> {
    Router::new()
        .route("/", get(index))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/stats", get(stats))
        .route("/api/list", get(list))
        .route("/api/file", get(download))
        .route("/api/upload", put(upload))
        .route("/api/remove", post(remove))
        .route("/api/history", get(history))
        .route("/api/restore", post(restore))
        .route("/api/trash", get(trash))
}

async fn index() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        Html(INDEX),
    )
}

#[derive(Deserialize)]
struct LoginReq {
    token: String,
}

async fn login(State(s): State<Arc<Server>>, headers: HeaderMap, Json(req): Json<LoginReq>) -> ApiResult<Response> {
    if !same(req.token.trim(), &s.token) {
        // Slow down guessing.
        tokio::time::sleep(Duration::from_millis(800)).await;
        return Err(ApiError::Unauthorized);
    }
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = format!(
        "tide_session={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_AGE}{}",
        s.session,
        if secure { "; Secure" } else { "" }
    );
    Ok(([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}

async fn logout() -> impl IntoResponse {
    (
        [(header::SET_COOKIE, "tide_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")],
        StatusCode::NO_CONTENT,
    )
}

#[derive(Serialize)]
struct Stats {
    files: i64,
    bytes: i64,
    stored: i64,
    seq: i64,
}

async fn stats(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<Stats>> {
    s.check(&headers)?;
    s.with_db(|conn| {
        let (files, bytes) = conn.query_row(
            "SELECT count(*), coalesce(sum(size), 0) FROM files WHERE deleted = 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let stored = conn.query_row("SELECT coalesce(sum(size), 0) FROM chunks", [], |r| r.get(0))?;
        Ok(Json(Stats { files, bytes, stored, seq: crate::current_seq(conn)? }))
    })
    .await
}

#[derive(Deserialize)]
struct DirQuery {
    #[serde(default)]
    dir: String,
}

#[derive(Serialize, Default)]
struct Folder {
    name: String,
    files: u64,
    size: u64,
    mtime: i64,
}

#[derive(Serialize)]
struct FileItem {
    name: String,
    path: String,
    size: u64,
    mtime: i64,
    version: i64,
}

#[derive(Serialize)]
struct Listing {
    dir: String,
    folders: Vec<Folder>,
    files: Vec<FileItem>,
}

fn like_prefix(dir: &str) -> String {
    let escaped: String = dir
        .chars()
        .flat_map(|c| match c {
            '%' | '_' | '\\' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    format!("{escaped}/%")
}

/// The live files under `dir` (all of them for the root).
fn files_under(conn: &rusqlite::Connection, dir: &str) -> rusqlite::Result<Vec<Entry>> {
    let rows = if dir.is_empty() {
        let mut stmt = conn.prepare(&format!("SELECT {ENTRY_COLS} FROM files WHERE deleted = 0"))?;
        stmt.query_map([], row_entry)?.collect::<Result<Vec<_>, _>>()?
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLS} FROM files WHERE deleted = 0 AND path LIKE ?1 ESCAPE '\\'"
        ))?;
        stmt.query_map([like_prefix(dir)], row_entry)?.collect::<Result<Vec<_>, _>>()?
    };
    // LIKE ignores ASCII case; paths do not.
    let prefix = format!("{dir}/");
    Ok(rows.into_iter().filter(|e| dir.is_empty() || e.path.starts_with(&prefix)).collect())
}

fn clean_dir(dir: &str) -> ApiResult<String> {
    let dir = dir.trim_matches('/');
    if !dir.is_empty() && !valid_path(dir) {
        return Err(ApiError::BadRequest("bad folder".into()));
    }
    Ok(dir.to_owned())
}

async fn list(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<DirQuery>) -> ApiResult<Json<Listing>> {
    s.check(&headers)?;
    let dir = clean_dir(&q.dir)?;
    s.with_db(move |conn| {
        let skip = if dir.is_empty() { 0 } else { dir.len() + 1 };
        let mut folders: BTreeMap<String, Folder> = BTreeMap::new();
        let mut files = Vec::new();
        for e in files_under(conn, &dir)? {
            let rest = &e.path[skip..];
            match rest.split_once('/') {
                Some((name, _)) => {
                    let f = folders.entry(name.to_owned()).or_insert_with(|| Folder { name: name.to_owned(), ..Default::default() });
                    f.files += 1;
                    f.size += e.size;
                    f.mtime = f.mtime.max(e.mtime);
                }
                None => files.push(FileItem { name: rest.to_owned(), path: e.path.clone(), size: e.size, mtime: e.mtime, version: e.version }),
            }
        }
        files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(Json(Listing { dir, folders: folders.into_values().collect(), files }))
    })
    .await
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
    /// A version from the history instead of the current one.
    version: Option<i64>,
    /// Shown in the browser rather than saved: `1` or `true`.
    #[serde(default)]
    inline: Option<String>,
}

impl FileQuery {
    fn inline(&self) -> bool {
        matches!(self.inline.as_deref(), Some("1" | "true"))
    }
}

async fn download(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<FileQuery>) -> ApiResult<Response> {
    s.check(&headers)?;
    let path = q.path.clone();
    let version = q.version;
    let entry = s
        .with_db(move |conn| {
            if let Some(v) = version {
                return Ok(conn
                    .query_row(
                        "SELECT path, version, 0, size, mtime, hash, chunks FROM history WHERE path = ?1 AND version = ?2",
                        params![path, v],
                        row_entry,
                    )
                    .optional()?
                    .or(entry_by_key(conn, &path_key(&path))?.filter(|e| e.version == v && !e.deleted)));
            }
            Ok(entry_by_key(conn, &path_key(&path))?.filter(|e| !e.deleted))
        })
        .await?;
    let Some(entry) = entry else {
        return Ok((StatusCode::NOT_FOUND, "not found").into_response());
    };

    let dir = s.chunks_dir.clone();
    let stream = futures_util::stream::iter(entry.chunks.clone()).then(move |c| {
        let p = dir.join(&c.h[..2]).join(&c.h);
        async move { tokio::fs::read(p).await.map(axum::body::Bytes::from) }
    });
    let name = entry.path.rsplit('/').next().unwrap_or("file");
    let disposition = format!(
        "{}; filename*=UTF-8''{}",
        if q.inline() { "inline" } else { "attachment" },
        percent_encode(name)
    );
    let mut resp = Body::from_stream(stream).into_response();
    let h = resp.headers_mut();
    let mime = content_type(name);
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(entry.size));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Previews must not run scripts with the UI's cookie (an SVG or HTML
    // file opened inline would). Not for PDFs: browsers refuse to show them
    // in a sandbox, and their viewers run apart from the page.
    if mime != "application/pdf" {
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'"));
    }
    Ok(resp)
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml" | "ini" | "rs" | "py" | "js" | "ts"
        | "c" | "h" | "cpp" | "hpp" | "go" | "java" | "sh" | "ps1" | "bat" | "sql" | "css" | "xml" | "lua" | "tex" => {
            "text/plain; charset=utf-8"
        }
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "mov" => "video/quicktime",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "pdf" => "application/pdf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

#[derive(Deserialize)]
struct UploadQuery {
    path: String,
    /// The file's modification time, Unix ms.
    mtime: Option<i64>,
}

/// `PUT /api/upload?path=..`: the body is the whole file. It is spooled to
/// disk, cut into the same chunks clients make (so it deduplicates with
/// them), and committed over whatever is at that path.
async fn upload(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    let path = q.path.trim_matches('/').to_owned();
    if !valid_path(&path) {
        return Err(ApiError::BadRequest(format!("this name cannot be synced to Windows: {path}")));
    }
    let tmp = s.chunks_dir.join("tmp").join(format!("upload-{}", s.nonce.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let spooled = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut stream = body.into_data_stream();
        while let Some(frame) = stream.next().await {
            let bytes = frame.map_err(|e| ApiError::BadRequest(format!("upload interrupted: {e}")))?;
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        Ok::<_, ApiError>(())
    }
    .await;
    if let Err(e) = spooled {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

    let server = s.clone();
    let mtime = q.mtime.unwrap_or_else(now_ms);
    let tmp2 = tmp.clone();
    let result = tokio::task::spawn_blocking(move || -> ApiResult<i64> {
        let file = std::fs::File::open(&tmp2)?;
        let mut whole = blake3::Hasher::new();
        let mut chunks = Vec::new();
        let mut size = 0u64;
        for chunk in fastcdc::v2020::StreamCDC::new(file, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX) {
            let chunk = chunk.map_err(|e| ApiError::Internal(e.into()))?;
            whole.update(&chunk.data);
            size += chunk.length as u64;
            let h = blake3::hash(&chunk.data).to_hex().to_string();
            server.store_chunk(&h, &chunk.data)?;
            chunks.push(ChunkRef { h, n: chunk.length as u32 });
        }
        let req = CommitReq { path, base_version: None, size, mtime, hash: whole.finalize().to_hex().to_string(), chunks };
        let mut conn = server.db.lock().unwrap_or_else(|e| e.into_inner());
        commit_entry(&mut conn, &req, true)
    })
    .await
    .map_err(|e| ApiError::Internal(e.into()));
    let _ = tokio::fs::remove_file(&tmp).await;
    let version = result??;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

impl Server {
    /// Stores a chunk unless the index has it (blocking).
    fn store_chunk(&self, hash: &str, data: &[u8]) -> ApiResult<()> {
        {
            let conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
            if conn.prepare_cached("SELECT 1 FROM chunks WHERE hash = ?1")?.exists([hash])? {
                return Ok(());
            }
        }
        let dest = self.chunk_path(hash);
        std::fs::create_dir_all(dest.parent().unwrap())?;
        let tmp = self.chunks_dir.join("tmp").join(format!("{hash}.{}", self.nonce.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        drop(f);
        std::fs::rename(&tmp, &dest)?;
        let conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR IGNORE INTO chunks(hash, size, created) VALUES (?1, ?2, ?3)",
            params![hash, data.len() as i64, now_ms()],
        )?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct RemoveReq {
    path: String,
    /// Remove everything under `path` instead of one file.
    #[serde(default)]
    dir: bool,
}

#[derive(Serialize)]
struct Removed {
    removed: u64,
}

async fn remove(State(s): State<Arc<Server>>, headers: HeaderMap, Json(req): Json<RemoveReq>) -> ApiResult<Json<Removed>> {
    s.check(&headers)?;
    let path = clean_dir(&req.path)?;
    if path.is_empty() {
        return Err(ApiError::BadRequest("refusing to remove everything".into()));
    }
    let (removed, last) = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let doomed = if req.dir {
                files_under(&tx, &path)?
            } else {
                entry_by_key(&tx, &path_key(&path))?.filter(|e| !e.deleted).into_iter().collect()
            };
            let mut last = 0;
            for e in &doomed {
                last = tombstone(&tx, e)?;
            }
            tx.commit()?;
            Ok((doomed.len() as u64, last))
        })
        .await?;
    if removed > 0 {
        s.publish(last);
    }
    Ok(Json(Removed { removed }))
}

#[derive(Serialize)]
struct Version {
    version: i64,
    size: u64,
    mtime: i64,
    /// When this version was replaced (Unix ms); `None` for the current one.
    replaced_at: Option<i64>,
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

async fn history(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<PathQuery>) -> ApiResult<Json<Vec<Version>>> {
    s.check(&headers)?;
    s.with_db(move |conn| {
        let mut out = Vec::new();
        if let Some(e) = entry_by_key(conn, &path_key(&q.path))?.filter(|e| !e.deleted) {
            out.push(Version { version: e.version, size: e.size, mtime: e.mtime, replaced_at: None });
        }
        let mut stmt = conn.prepare(
            "SELECT version, size, mtime, replaced_at FROM history WHERE path = ?1 ORDER BY version DESC LIMIT 200",
        )?;
        let rows = stmt.query_map([&q.path], |r| {
            Ok(Version { version: r.get(0)?, size: r.get::<_, i64>(1)? as u64, mtime: r.get(2)?, replaced_at: r.get(3)? })
        })?;
        for row in rows {
            out.push(row?);
        }
        Ok(Json(out))
    })
    .await
}

#[derive(Deserialize)]
struct RestoreReq {
    path: String,
    version: i64,
}

async fn restore(State(s): State<Arc<Server>>, headers: HeaderMap, Json(req): Json<RestoreReq>) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    let version = s
        .with_db(move |conn| {
            let old = conn
                .query_row(
                    "SELECT path, version, 0, size, mtime, hash, chunks FROM history WHERE path = ?1 AND version = ?2",
                    params![req.path, req.version],
                    row_entry,
                )
                .optional()?
                .ok_or_else(|| ApiError::BadRequest("no such version (only the last 10 are kept)".into()))?;
            let commit = CommitReq {
                path: old.path,
                base_version: None,
                size: old.size,
                mtime: old.mtime,
                hash: old.hash,
                chunks: old.chunks,
            };
            commit_entry(conn, &commit, true)
        })
        .await?;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

#[derive(Serialize)]
struct Trashed {
    path: String,
    /// The last version before the deletion (what a restore brings back).
    version: i64,
    size: u64,
    deleted_at: i64,
}

async fn trash(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<Vec<Trashed>>> {
    s.check(&headers)?;
    s.with_db(|conn| {
        let mut stmt = conn.prepare(
            "SELECT h.path, h.version, h.size, h.replaced_at
             FROM files f JOIN history h ON h.path = f.path
             WHERE f.deleted = 1
               AND h.version = (SELECT max(version) FROM history WHERE path = f.path)
             ORDER BY h.replaced_at DESC LIMIT 2000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Trashed { path: r.get(0)?, version: r.get(1)?, size: r.get::<_, i64>(2)? as u64, deleted_at: r.get(3)? })
        })?;
        Ok(Json(rows.collect::<Result<Vec<_>, _>>()?))
    })
    .await
}
