//! The web UI: a single embedded page, and the endpoints it uses beyond the
//! sync API: browse, download, upload, new folders, move and rename, delete,
//! history, trash.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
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
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::dav::{self, serve};
use crate::zip::{ZipItem, stream_zip};
use crate::{ApiError, ApiResult, ENTRY_COLS, Server, commit_entry, entry_by_key, now_ms, row_entry, same, ts};

/// Default part size for chunked web uploads (4 MiB — safely below Cloudflare's
/// 100 MB proxy cap while keeping memory usage low).
const UPLOAD_PART_SIZE: u64 = 4 * 1024 * 1024;
const MAX_PART_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct UploadSession {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub base: Option<i64>,
    pub tmp: PathBuf,
    pub received: u64,
    pub touched: i64,
}

const INDEX: &str = include_str!("../web/index.html");
/// hls.js 1.7.5 (Apache-2.0, see web/hls.LICENSE), which plays TS videos.
const HLS_JS: &str = include_str!("../web/hls.min.js");
pub(crate) const PREVIEW_CSP: &str = "sandbox; default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'";
const SESSION_AGE: u64 = 30 * 24 * 3600;

pub(crate) fn routes() -> Router<Arc<Server>> {
    Router::new()
        .route("/", get(index))
        .route("/hls-1.7.5.min.js", get(hls_js))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/stats", get(stats))
        .route("/api/list", get(list))
        .route("/api/search", get(search))
        .route("/api/file", get(download))
        .route("/api/zip", get(zip_dir).post(zip_batch))
        .route("/api/playlist", get(playlist))
        .route("/api/upload", put(upload))
        .route("/api/upload/init", post(upload_init))
        .route("/api/upload/part", put(upload_part))
        .route("/api/upload/finish", post(upload_finish))
        .route("/api/upload/abort", post(upload_abort))
        .route("/api/remove", post(remove))
        .route("/api/mkdir", post(mkdir))
        .route("/api/move", post(move_to))
        .route("/api/history", get(history))
        .route("/api/restore", post(restore))
        .route("/api/trash", get(trash))
        .route("/api/trash/purge", post(trash_purge))
        .route("/api/gc", post(run_gc))
        .route("/api/dav/passwords", get(dav_list).post(dav_add))
        .route("/api/dav/passwords/remove", post(dav_remove))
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

async fn hls_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            // Its name has the version in it.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        HLS_JS,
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
    history_versions: i64,
    trash_days: u64,
    shares: i64,
    dav_passwords: i64,
}

async fn stats(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<Stats>> {
    s.check(&headers)?;
    let history_versions = s.history_versions();
    let trash_days = s.trash_days();
    s.with_db(move |conn| {
        let (files, bytes) = conn.query_row(
            "SELECT count(*), coalesce(sum(size), 0) FROM files WHERE deleted = 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let stored = conn.query_row("SELECT coalesce(sum(size), 0) FROM chunks", [], |r| r.get(0))?;
        let shares = conn.query_row("SELECT count(*) FROM shares", [], |r| r.get(0))?;
        let dav_passwords = conn.query_row("SELECT count(*) FROM dav_passwords", [], |r| r.get(0))?;
        Ok(Json(Stats {
            files,
            bytes,
            stored,
            seq: crate::current_seq(conn)?,
            history_versions,
            trash_days,
            shares,
            dav_passwords,
        }))
    })
    .await
}

#[derive(Deserialize)]
struct DirQuery {
    #[serde(default)]
    dir: String,
}

#[derive(Serialize, Default)]
pub(crate) struct Folder {
    pub name: String,
    pub files: u64,
    pub size: u64,
    pub mtime: i64,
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
pub(crate) fn files_under(conn: &rusqlite::Connection, dir: &str) -> rusqlite::Result<Vec<Entry>> {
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

pub(crate) fn clean_dir(dir: &str) -> ApiResult<String> {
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
        // Empty folders made here or through WebDAV.
        for (name, created) in dav::empty_children(conn, &dir)? {
            folders.entry(name.clone()).or_insert(Folder { name, mtime: created, ..Default::default() });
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

impl Server {
    /// The file's current version or, if given, that one.
    async fn version_of(self: &Arc<Self>, path: String, version: Option<i64>) -> ApiResult<Entry> {
        self.with_db(move |conn| {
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
        .await?
        .ok_or(ApiError::Status(StatusCode::NOT_FOUND, "not found"))
    }

    fn source(&self, entry: &Entry) -> ts::Source {
        ts::Source::new(entry.chunks.iter().map(|c| (self.chunk_path(&c.h), c.n as u64)))
    }
}

/// Runs file reads apart from the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> ApiResult<T> {
    Ok(tokio::task::spawn_blocking(f).await.map_err(|e| ApiError::Internal(e.into()))??)
}

async fn download(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<FileQuery>) -> ApiResult<Response> {
    s.check(&headers)?;
    let disposition = if q.inline() { "inline" } else { "attachment" };
    let entry = s.version_of(q.path, q.version).await?;
    let name = entry.path.rsplit('/').next().unwrap_or("file");
    let mut mime = content_type(name);
    // `.ts` is TypeScript or a video.
    if name.to_ascii_lowercase().ends_with(".ts") {
        let mut source = s.source(&entry);
        if blocking(move || ts::is_ts(&mut source)).await? {
            mime = "video/mp2t";
        }
    }
    let mut resp = serve(&s, &entry, mime, &headers, false);
    if let Ok(v) = HeaderValue::from_str(&format!("{disposition}; filename*=UTF-8''{}", percent_encode(name))) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

/// `GET /api/playlist?path=..`: a TS video as an HLS playlist, whose pieces are
/// ranges of `/api/file`. 415 if the file is something else, 422 if no browser
/// can play it.
async fn playlist(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<FileQuery>) -> ApiResult<Response> {
    const KEPT: usize = 32;
    s.check(&headers)?;
    let entry = s.version_of(q.path, q.version).await?;
    let known = {
        let cuts = s.ts_cuts.lock().unwrap_or_else(|e| e.into_inner());
        cuts.iter().find(|c| c.0 == entry.hash).map(|c| c.1.clone())
    };
    let pieces = match known {
        Some(p) => p,
        None => {
            let mut source = s.source(&entry);
            let pieces = blocking(move || ts::pieces(&mut source)).await?.map_err(|e| match e {
                ts::Unfit::NotTs => ApiError::Status(StatusCode::UNSUPPORTED_MEDIA_TYPE, "not a TS video"),
                ts::Unfit::Codec => ApiError::Status(StatusCode::UNPROCESSABLE_ENTITY, "browsers cannot play this video's format"),
            })?;
            let pieces = Arc::new(pieces);
            let mut cuts = s.ts_cuts.lock().unwrap_or_else(|e| e.into_inner());
            cuts.push_front((entry.hash.clone(), pieces.clone()));
            cuts.truncate(KEPT);
            pieces
        }
    };
    // This version, also when the file is replaced while it plays.
    let url = format!("/api/file?path={}&version={}&inline=1", percent_encode(&entry.path), entry.version);
    let headers = [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), (header::CACHE_CONTROL, "private, no-cache")];
    Ok((headers, ts::playlist(&url, &pieces)).into_response())
}

pub(crate) fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

pub(crate) fn content_type(name: &str) -> &'static str {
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
        "mkv" => "video/x-matroska",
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
    /// The version this was edited from: refused (409) if the file has
    /// changed since. `0`: refused if there is a file. Without it, whatever
    /// is there is replaced.
    base: Option<i64>,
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
    let folder = |conn: &rusqlite::Connection, path: &str| -> ApiResult<()> {
        if dav::is_dir(conn, path)? {
            return Err(ApiError::Status(StatusCode::CONFLICT, "这里已经有同名的文件夹"));
        }
        Ok(())
    };
    let p = path.clone();
    s.with_db(move |conn| folder(conn, &p)).await?;
    let content = s.ingest(body).await?;
    let mtime = q.mtime.unwrap_or_else(now_ms);
    let version = s
        .with_db(move |conn| {
            folder(conn, &path)?;
            let mut commit = content.commit_as(path, mtime);
            match q.base {
                None => commit_entry(conn, &commit, true),
                // A new file, also where one was deleted.
                Some(0) => match entry_by_key(conn, &path_key(&commit.path))? {
                    Some(e) if !e.deleted => Err(ApiError::Conflict(Some(e))),
                    _ => commit_entry(conn, &commit, true),
                },
                Some(base) => {
                    commit.base_version = Some(base);
                    commit_entry(conn, &commit, false)
                }
            }
        })
        .await?;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

/// A file body whose chunks are in the store.
pub(crate) struct Content {
    pub size: u64,
    pub hash: String,
    pub chunks: Vec<ChunkRef>,
}

impl Content {
    pub fn commit_as(self, path: String, mtime: i64) -> CommitReq {
        CommitReq { path, base_version: None, size: self.size, mtime, hash: self.hash, chunks: self.chunks }
    }
}

impl Server {
    /// The bytes `range` of `entry`, one chunk in memory at a time.
    pub(crate) fn content(&self, entry: &Entry, range: std::ops::Range<u64>) -> Body {
        let mut at = 0;
        let mut parts = Vec::new();
        for c in &entry.chunks {
            let (start, end) = (at, at + c.n as u64);
            at = end;
            if start < range.end && end > range.start {
                let cut = (range.start.max(start) - start) as usize..(range.end.min(end) - start) as usize;
                parts.push((self.chunk_path(&c.h), cut));
            }
        }
        Body::from_stream(futures_util::stream::iter(parts).then(|(path, cut)| async move {
            let data = axum::body::Bytes::from(tokio::fs::read(path).await?);
            if cut.end > data.len() {
                return Err(std::io::Error::other("chunk shorter than its index entry"));
            }
            Ok(data.slice(cut))
        }))
    }

    /// Receives a whole file into the chunk store. Nothing refers to the
    /// chunks until they are committed; an interrupted body is an error.
    pub(crate) async fn ingest(self: &Arc<Self>, body: Body) -> ApiResult<Content> {
        let tmp = self.chunks_dir.join("tmp").join(format!("upload-{}", self.nonce.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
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

        let server = self.clone();
        let tmp2 = tmp.clone();
        let result = server.ingest_file(tmp2).await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }

    /// Cuts an already-spooled file into FastCDC chunks and stores them.
    pub(crate) async fn ingest_file(self: &Arc<Self>, file_path: PathBuf) -> ApiResult<Content> {
        let server = self.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<Content> {
            let file = std::fs::File::open(&file_path)?;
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
            Ok(Content { size, hash: whole.finalize().to_hex().to_string(), chunks })
        })
        .await
        .map_err(|e| ApiError::Internal(e.into()))?
    }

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
    let s2 = s.clone();
    let (removed, last) = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let done = dav::remove_path(&s2, &tx, &path, req.dir)?;
            tx.commit()?;
            Ok(done)
        })
        .await?;
    if removed > 0 {
        s.publish(last);
    }
    Ok(Json(Removed { removed }))
}

#[derive(Deserialize)]
struct MkdirReq {
    path: String,
}

#[derive(Serialize)]
struct Made {
    /// The new folder, spelled as its parent is.
    path: String,
}

/// `POST /api/mkdir`: an empty folder. It shows here and over WebDAV; the
/// sync clients see it once a file is in it.
async fn mkdir(State(s): State<Arc<Server>>, headers: HeaderMap, Json(req): Json<MkdirReq>) -> ApiResult<Json<Made>> {
    s.check(&headers)?;
    let path = clean_name(&req.path)?;
    let s2 = s.clone();
    let path = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let path = dav::make_dir(&s2, &tx, &path)?;
            tx.commit()?;
            Ok(path)
        })
        .await?;
    Ok(Json(Made { path }))
}

#[derive(Deserialize)]
struct MoveReq {
    from: String,
    to: String,
}

/// `POST /api/move`: moves or renames a file or a folder with all in it.
/// Nothing at the destination is replaced. The files keep their history at
/// the old path; the sync clients see deletions there and new files here.
async fn move_to(State(s): State<Arc<Server>>, headers: HeaderMap, Json(req): Json<MoveReq>) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    let (from, to) = (clean_dir(&req.from)?, clean_name(&req.to)?);
    if from.is_empty() {
        return Err(ApiError::BadRequest("不能移动最外层文件夹".into()));
    }
    let s2 = s.clone();
    let version = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let last = dav::move_path(&s2, &tx, &from, &to)?;
            tx.commit()?;
            Ok(last)
        })
        .await?;
    s.publish(version);
    Ok(Json(CommitResp { version }))
}

/// A path for something new: not the root, and a name Windows accepts.
fn clean_name(path: &str) -> ApiResult<String> {
    let path = path.trim_matches('/');
    if path.is_empty() || !valid_path(path) {
        return Err(ApiError::BadRequest(format!("Windows 不允许这样的名字：{path}")));
    }
    Ok(path.to_owned())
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
               -- Not what a move or rename left behind: that is still there.
               AND NOT EXISTS (SELECT 1 FROM files l WHERE l.deleted = 0 AND l.hash = h.hash)
             ORDER BY h.replaced_at DESC LIMIT 2000",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Trashed { path: r.get(0)?, version: r.get(1)?, size: r.get::<_, i64>(2)? as u64, deleted_at: r.get(3)? })
        })?;
        Ok(Json(rows.collect::<Result<Vec<_>, _>>()?))
    })
    .await
}

// ---- global search ----

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

#[derive(Serialize)]
struct SearchFolder {
    name: String,
    path: String,
    files: u64,
    size: u64,
    mtime: i64,
}

#[derive(Serialize)]
struct SearchResp {
    query: String,
    folders: Vec<SearchFolder>,
    files: Vec<FileItem>,
}

async fn search(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<SearchQuery>) -> ApiResult<Json<SearchResp>> {
    s.check(&headers)?;
    let query = q.q.trim().to_owned();
    if query.is_empty() {
        return Ok(Json(SearchResp { query, folders: Vec::new(), files: Vec::new() }));
    }
    let needle = query.to_lowercase();
    s.with_db(move |conn| {
        let mut dir_stats: BTreeMap<String, (u64, u64, i64)> = BTreeMap::new();
        let mut files = Vec::new();
        let mut stmt = conn.prepare("SELECT path, version, size, mtime FROM files WHERE deleted = 0 ORDER BY path")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)?))
        })?;
        for row in rows {
            let (path, version, size, mtime) = row?;
            // Accumulate parent directory stats so matching folders show counts/sizes.
            let mut cur = path.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                let e = dir_stats.entry(parent.to_owned()).or_insert((0, 0, 0));
                e.0 += 1;
                e.1 += size;
                e.2 = e.2.max(mtime);
                cur = parent;
            }
            let name = path.rsplit('/').next().unwrap_or(&path);
            if path.to_lowercase().contains(&needle) && files.len() < 200 {
                files.push(FileItem { name: name.to_owned(), path, size, mtime, version });
            }
        }
        // Include empty folders created via web/WebDAV.
        let mut empty_stmt = conn.prepare("SELECT path, created FROM dav_dirs")?;
        for row in empty_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (path, created) = row?;
            dir_stats.entry(path).or_insert((0, 0, created));
        }
        let mut folders = Vec::new();
        for (path, (count, size, mtime)) in dir_stats {
            let name = path.rsplit('/').next().unwrap_or(&path);
            if name.to_lowercase().contains(&needle) && folders.len() < 100 {
                folders.push(SearchFolder { name: name.to_owned(), path, files: count, size, mtime });
            }
        }
        files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        folders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(Json(SearchResp { query, folders, files }))
    })
    .await
}

// ---- ZIP download (folder or batch selection) ----

async fn zip_dir(State(s): State<Arc<Server>>, headers: HeaderMap, Query(q): Query<DirQuery>) -> ApiResult<Response> {
    s.check(&headers)?;
    let dir = clean_dir(&q.dir)?;
    let d = dir.clone();
    let entries = s.with_db(move |conn| Ok(files_under(conn, &d)?)).await?;
    if entries.is_empty() {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "folder has no files"));
    }
    let skip = if dir.is_empty() { 0 } else { dir.len() + 1 };
    let items = entries
        .into_iter()
        .map(|entry| ZipItem { name: entry.path[skip..].to_owned(), entry })
        .collect();
    let name = if dir.is_empty() { "tide-files.zip".to_owned() } else { format!("{}.zip", dir.rsplit('/').next().unwrap_or("folder")) };
    Ok(stream_zip(s, &name, items))
}

#[derive(Deserialize)]
struct BatchTarget {
    path: String,
    #[serde(default)]
    dir: bool,
}

#[derive(Deserialize)]
struct ZipBatchReq {
    items: Vec<BatchTarget>,
    #[serde(default)]
    name: Option<String>,
}

async fn zip_batch(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<ZipBatchReq>,
) -> ApiResult<Response> {
    s.check(&headers)?;
    if req.items.is_empty() || req.items.len() > 2000 {
        return Err(ApiError::BadRequest("bad item list".into()));
    }
    let mut cleaned = Vec::with_capacity(req.items.len());
    for it in req.items {
        let p = clean_dir(&it.path)?;
        if p.is_empty() {
            return Err(ApiError::BadRequest("cannot batch-zip root".into()));
        }
        cleaned.push((p, it.dir));
    }
    let zip_items = s
        .with_db(move |conn| {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for (path, is_dir) in cleaned {
                let parent_len = path.rfind('/').map_or(0, |i| i + 1);
                if is_dir {
                    for entry in files_under(conn, &path)? {
                        if seen.insert(path_key(&entry.path)) {
                            let rel = entry.path[parent_len..].to_owned();
                            out.push(ZipItem { name: rel, entry });
                        }
                    }
                } else if let Some(entry) = entry_by_key(conn, &path_key(&path))?.filter(|e| !e.deleted) {
                    if seen.insert(path_key(&entry.path)) {
                        let rel = entry.path[parent_len..].to_owned();
                        out.push(ZipItem { name: rel, entry });
                    }
                }
            }
            Ok(out)
        })
        .await?;
    if zip_items.is_empty() {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "no files selected"));
    }
    let filename = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'))
        .map(|n| if n.ends_with(".zip") { n.to_owned() } else { format!("{n}.zip") })
        .unwrap_or_else(|| "tide-download.zip".to_owned());
    Ok(stream_zip(s, &filename, zip_items))
}

// ---- chunked / resumable web upload (Cloudflare-compatible) ----

#[derive(Deserialize)]
struct UploadInitReq {
    path: String,
    size: u64,
    #[serde(default)]
    mtime: Option<i64>,
    #[serde(default)]
    base: Option<i64>,
}

#[derive(Serialize)]
struct UploadInitResp {
    id: String,
    part_size: u64,
}

async fn upload_init(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<UploadInitReq>,
) -> ApiResult<Json<UploadInitResp>> {
    s.check(&headers)?;
    let path = req.path.trim_matches('/').to_owned();
    if !valid_path(&path) {
        return Err(ApiError::BadRequest(format!("this name cannot be synced to Windows: {path}")));
    }
    let p = path.clone();
    s.with_db(move |conn| {
        if dav::is_dir(conn, &p)? {
            return Err(ApiError::Status(StatusCode::CONFLICT, "这里已经有同名的文件夹"));
        }
        Ok(())
    })
    .await?;

    let mut rand = [0u8; 12];
    getrandom::fill(&mut rand).map_err(|e| ApiError::Internal(anyhow::anyhow!("getting random bytes: {e}")))?;
    let id: String = rand.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = s.chunks_dir.join("tmp").join(format!("part-{id}"));
    tokio::fs::File::create(&tmp).await?;
    let session = UploadSession {
        path,
        size: req.size,
        mtime: req.mtime.unwrap_or_else(now_ms),
        base: req.base,
        tmp,
        received: 0,
        touched: now_ms(),
    };
    s.uploads.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), session);
    Ok(Json(UploadInitResp { id, part_size: UPLOAD_PART_SIZE }))
}

#[derive(Deserialize)]
struct UploadPartQuery {
    id: String,
    offset: u64,
}

#[derive(Serialize)]
struct UploadPartResp {
    received: u64,
}

async fn upload_part(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Query(q): Query<UploadPartQuery>,
    body: Body,
) -> ApiResult<Json<UploadPartResp>> {
    s.check(&headers)?;
    let (tmp, expected_size) = {
        let mut ups = s.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = ups.get_mut(&q.id) else {
            return Err(ApiError::Status(StatusCode::NOT_FOUND, "upload session not found"));
        };
        if q.offset > sess.size {
            return Err(ApiError::BadRequest("offset past file size".into()));
        }
        sess.touched = now_ms();
        (sess.tmp.clone(), sess.size)
    };
    let mut file = tokio::fs::OpenOptions::new().write(true).open(&tmp).await?;
    file.seek(std::io::SeekFrom::Start(q.offset)).await?;
    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(frame) = stream.next().await {
        let bytes = frame.map_err(|e| ApiError::BadRequest(format!("upload interrupted: {e}")))?;
        written += bytes.len() as u64;
        if written > MAX_PART_BYTES || q.offset + written > expected_size {
            return Err(ApiError::BadRequest("part exceeds declared size".into()));
        }
        file.write_all(&bytes).await?;
    }
    file.flush().await?;
    let end = q.offset + written;
    let received = {
        let mut ups = s.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = ups.get_mut(&q.id) else {
            return Err(ApiError::Status(StatusCode::NOT_FOUND, "upload session not found"));
        };
        sess.received = sess.received.max(end);
        sess.touched = now_ms();
        sess.received
    };
    Ok(Json(UploadPartResp { received }))
}

#[derive(Deserialize)]
struct UploadIdReq {
    id: String,
}

async fn upload_finish(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<UploadIdReq>,
) -> ApiResult<Json<CommitResp>> {
    s.check(&headers)?;
    let sess = {
        let mut ups = s.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = ups.remove(&req.id) else {
            return Err(ApiError::Status(StatusCode::NOT_FOUND, "upload session not found"));
        };
        sess
    };
    let res = async {
        let meta = tokio::fs::metadata(&sess.tmp).await?;
        if meta.len() != sess.size {
            return Err(ApiError::BadRequest(format!(
                "incomplete upload: got {} of {} bytes",
                meta.len(),
                sess.size
            )));
        }
        let content = s.ingest_file(sess.tmp.clone()).await?;
        let path = sess.path;
        let mtime = sess.mtime;
        let base = sess.base;
        let version = s
            .with_db(move |conn| {
                if dav::is_dir(conn, &path)? {
                    return Err(ApiError::Status(StatusCode::CONFLICT, "这里已经有同名的文件夹"));
                }
                let mut commit = content.commit_as(path, mtime);
                match base {
                    None => commit_entry(conn, &commit, true),
                    Some(0) => match entry_by_key(conn, &path_key(&commit.path))? {
                        Some(e) if !e.deleted => Err(ApiError::Conflict(Some(e))),
                        _ => commit_entry(conn, &commit, true),
                    },
                    Some(base) => {
                        commit.base_version = Some(base);
                        commit_entry(conn, &commit, false)
                    }
                }
            })
            .await?;
        s.publish(version);
        Ok(Json(CommitResp { version }))
    }
    .await;
    let _ = tokio::fs::remove_file(&sess.tmp).await;
    res
}

async fn upload_abort(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<UploadIdReq>,
) -> ApiResult<StatusCode> {
    s.check(&headers)?;
    let sess = s.uploads.lock().unwrap_or_else(|e| e.into_inner()).remove(&req.id);
    if let Some(sess) = sess {
        let _ = tokio::fs::remove_file(&sess.tmp).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---- trash purge, manual GC & WebDAV password management ----

#[derive(Deserialize)]
struct PurgeReq {
    /// Omit to empty the entire trash; set to permanently delete one trashed file.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Serialize)]
struct PurgeResp {
    purged: u64,
}

async fn trash_purge(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<PurgeReq>,
) -> ApiResult<Json<PurgeResp>> {
    s.check(&headers)?;
    let path = req.path;
    let purged = s
        .with_db(move |conn| {
            let n = if let Some(p) = path {
                conn.execute(
                    "DELETE FROM history WHERE path = ?1 AND EXISTS (SELECT 1 FROM files WHERE path = ?1 AND deleted = 1)",
                    [p],
                )?
            } else {
                conn.execute(
                    "DELETE FROM history WHERE path IN (SELECT path FROM files WHERE deleted = 1)",
                    [],
                )?
            };
            Ok(n as u64)
        })
        .await?;
    Ok(Json(PurgeResp { purged }))
}

#[derive(Serialize)]
struct GcResp {
    chunks: u64,
    bytes: u64,
}

async fn run_gc(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<GcResp>> {
    s.check(&headers)?;
    let s2 = s.clone();
    let (chunks, bytes) = tokio::task::spawn_blocking(move || s2.gc())
        .await
        .map_err(|e| ApiError::Internal(e.into()))?
        .map_err(ApiError::Internal)?;
    Ok(Json(GcResp { chunks, bytes }))
}

#[derive(Serialize)]
struct DavPasswordItem {
    name: String,
    dir: String,
    read_only: bool,
    created: i64,
}

async fn dav_list(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<Vec<DavPasswordItem>>> {
    s.check(&headers)?;
    let list = s
        .with_db(|conn| dav::list_passwords_in(conn).map_err(ApiError::Internal))
        .await?;
    Ok(Json(
        list.into_iter()
            .map(|p| DavPasswordItem { name: p.name, dir: p.dir, read_only: p.read_only, created: p.created })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct DavAddReq {
    name: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Serialize)]
struct DavAddResp {
    name: String,
    password: String,
    dir: String,
    read_only: bool,
}

async fn dav_add(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<DavAddReq>,
) -> ApiResult<Json<DavAddResp>> {
    s.check(&headers)?;
    let name = req.name.trim().to_owned();
    let dir = req.dir.trim_matches('/').to_owned();
    let read_only = req.read_only;
    let n2 = name.clone();
    let d2 = dir.clone();
    let password = s
        .with_db(move |conn| dav::add_password_in(conn, &n2, &d2, read_only).map_err(|e| ApiError::BadRequest(e.to_string())))
        .await?;
    Ok(Json(DavAddResp { name, password, dir, read_only }))
}

#[derive(Deserialize)]
struct DavRemoveReq {
    name: String,
}

async fn dav_remove(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<DavRemoveReq>,
) -> ApiResult<StatusCode> {
    s.check(&headers)?;
    let name = req.name;
    let removed = s
        .with_db(move |conn| dav::remove_password_in(conn, &name).map_err(ApiError::Internal))
        .await?;
    if !removed {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "password not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}
