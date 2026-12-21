//! Public read-only share links under `/s/{id}` and their management API
//! under `/api/shares`.
//!
//! Each share grants read-only access to one file or one folder, optionally
//! protected by a password (stored as a BLAKE3 derived key salted with the
//! share ID) and an expiration timestamp. Path resolution enforces strict
//! containment inside the shared target.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tide_proto::{Entry, path_key, valid_path};

use crate::dav;
use crate::web::{Folder, clean_dir, content_type, files_under, percent_encode};
use crate::zip::{ZipItem, stream_zip};
use crate::{ApiError, ApiResult, Server, entry_by_key, now_ms, same};

const SHARE_HTML: &str = include_str!("../web/share.html");
const SHARE_COOKIE_AGE: u64 = 7 * 24 * 3600;

pub(crate) fn routes() -> Router<Arc<Server>> {
    Router::new()
        // Owner management endpoints (authenticated)
        .route("/api/shares", get(list_shares).post(create_share))
        .route("/api/shares/delete", post(delete_share))
        // Public share endpoints
        .route("/s/{id}", get(share_page))
        .route("/s/{id}/info", get(share_info))
        .route("/s/{id}/unlock", post(share_unlock))
        .route("/s/{id}/list", get(share_list))
        .route("/s/{id}/file", get(share_file))
        .route("/s/{id}/zip", get(share_zip))
}

#[derive(Clone)]
struct ShareRow {
    id: String,
    path: String,
    is_dir: bool,
    password_hash: Option<String>,
    expires_at: Option<i64>,
    created_at: i64,
    downloads: i64,
}

impl ShareRow {
    fn expired(&self) -> bool {
        self.expires_at.is_some_and(|exp| now_ms() > exp)
    }

    fn display_name(&self) -> String {
        if self.path.is_empty() {
            "全部文件".into()
        } else {
            self.path.rsplit('/').next().unwrap_or(&self.path).to_owned()
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ShareInfo {
    pub id: String,
    pub path: String,
    pub is_dir: bool,
    pub has_password: bool,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub downloads: i64,
    pub expired: bool,
}

impl From<ShareRow> for ShareInfo {
    fn from(r: ShareRow) -> Self {
        let expired = r.expired();
        Self {
            id: r.id,
            path: r.path,
            is_dir: r.is_dir,
            has_password: r.password_hash.is_some(),
            expires_at: r.expires_at,
            created_at: r.created_at,
            downloads: r.downloads,
            expired,
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn new_share_id() -> anyhow::Result<String> {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getting random bytes: {e}"))?;
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    Ok(bytes.iter().map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char).collect())
}

fn share_password_hash(id: &str, password: &str) -> String {
    let material = format!("{id}:{password}");
    blake3::Hash::from(blake3::derive_key("tide share password v1", material.as_bytes()))
        .to_hex()
        .to_string()
}

fn share_cookie_value(id: &str, password_hash: &str) -> String {
    let material = format!("{id}:{password_hash}");
    blake3::Hash::from(blake3::derive_key("tide share session v1", material.as_bytes()))
        .to_hex()
        .to_string()
}

fn share_unlocked(share: &ShareRow, headers: &HeaderMap) -> bool {
    let Some(pw_hash) = &share.password_hash else {
        return true;
    };
    let expected = share_cookie_value(&share.id, pw_hash);
    let prefix = format!("tide_share_{}=", share.id);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(&prefix))
        .is_some_and(|v| same(v, &expected))
}

async fn load_share(s: &Arc<Server>, id: &str) -> ApiResult<ShareRow> {
    if !valid_id(id) {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "share not found"));
    }
    let id = id.to_owned();
    let row = s
        .with_db(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT id, path, is_dir, password_hash, expires_at, created_at, downloads FROM shares WHERE id = ?1",
                    [id],
                    |r| {
                        Ok(ShareRow {
                            id: r.get(0)?,
                            path: r.get(1)?,
                            is_dir: r.get::<_, i64>(2)? != 0,
                            password_hash: r.get(3)?,
                            expires_at: r.get(4)?,
                            created_at: r.get(5)?,
                            downloads: r.get(6)?,
                        })
                    },
                )
                .optional()?)
        })
        .await?;
    let Some(row) = row else {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "share not found"));
    };
    if row.expired() {
        return Err(ApiError::Status(StatusCode::GONE, "share expired"));
    }
    Ok(row)
}

// ---- Management API ----

async fn list_shares(State(s): State<Arc<Server>>, headers: HeaderMap) -> ApiResult<Json<Vec<ShareInfo>>> {
    s.check(&headers)?;
    let rows = s
        .with_db(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, path, is_dir, password_hash, expires_at, created_at, downloads
                 FROM shares ORDER BY created_at DESC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(ShareRow {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        is_dir: r.get::<_, i64>(2)? != 0,
                        password_hash: r.get(3)?,
                        expires_at: r.get(4)?,
                        created_at: r.get(5)?,
                        downloads: r.get(6)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    Ok(Json(rows.into_iter().map(ShareInfo::from).collect()))
}

#[derive(Deserialize)]
struct CreateShareReq {
    path: String,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    password: Option<String>,
    /// Lifetime in seconds; omitted or 0 means never expires.
    #[serde(default)]
    expires_in_secs: Option<u64>,
}

async fn create_share(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<CreateShareReq>,
) -> ApiResult<Json<ShareInfo>> {
    s.check(&headers)?;
    let path = clean_dir(&req.path)?;
    if path.is_empty() && !req.is_dir {
        return Err(ApiError::BadRequest("bad file path".into()));
    }
    let is_dir = req.is_dir;
    let password = req.password.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    let created_at = now_ms();
    let expires_at = req
        .expires_in_secs
        .filter(|&secs| secs > 0)
        .map(|secs| created_at.saturating_add((secs as i64).saturating_mul(1000)));
    let id = new_share_id().map_err(ApiError::Internal)?;
    let password_hash = password.as_deref().map(|p| share_password_hash(&id, p));

    let row = s
        .with_db(move |conn| {
            // Confirm the target exists.
            if is_dir {
                if !path.is_empty() && !dav::is_dir(conn, &path)? {
                    return Err(ApiError::Status(StatusCode::NOT_FOUND, "folder not found"));
                }
            } else {
                let exists = entry_by_key(conn, &path_key(&path))?.is_some_and(|e| !e.deleted);
                if !exists {
                    return Err(ApiError::Status(StatusCode::NOT_FOUND, "file not found"));
                }
            }
            conn.execute(
                "INSERT INTO shares(id, path, is_dir, password_hash, expires_at, created_at, downloads)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                params![id, path, is_dir as i64, password_hash, expires_at, created_at],
            )?;
            Ok(ShareRow { id, path, is_dir, password_hash, expires_at, created_at, downloads: 0 })
        })
        .await?;
    Ok(Json(ShareInfo::from(row)))
}

#[derive(Deserialize)]
struct DeleteShareReq {
    id: String,
}

async fn delete_share(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    Json(req): Json<DeleteShareReq>,
) -> ApiResult<StatusCode> {
    s.check(&headers)?;
    let id = req.id;
    let removed = s
        .with_db(move |conn| Ok(conn.execute("DELETE FROM shares WHERE id = ?1", [id])?))
        .await?;
    if removed == 0 {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "share not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---- Public Share Endpoints ----

async fn share_page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        Html(SHARE_HTML),
    )
}

#[derive(Serialize)]
struct PublicShareInfo {
    id: String,
    name: String,
    is_dir: bool,
    locked: bool,
    size: Option<u64>,
    mtime: Option<i64>,
    expires_at: Option<i64>,
}

async fn share_info(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<PublicShareInfo>> {
    let share = load_share(&s, &id).await?;
    let locked = !share_unlocked(&share, &headers);
    if locked {
        return Ok(Json(PublicShareInfo {
            id: share.id,
            name: if share.is_dir { "分享文件夹".into() } else { "加密文件".into() },
            is_dir: share.is_dir,
            locked: true,
            size: None,
            mtime: None,
            expires_at: share.expires_at,
        }));
    }
    if share.is_dir {
        let p = share.path.clone();
        let exists = s.with_db(move |conn| Ok(p.is_empty() || dav::is_dir(conn, &p)?)).await?;
        if !exists {
            return Err(ApiError::Status(StatusCode::NOT_FOUND, "shared folder no longer exists"));
        }
        return Ok(Json(PublicShareInfo {
            name: share.display_name(),
            id: share.id,
            is_dir: true,
            locked: false,
            size: None,
            mtime: None,
            expires_at: share.expires_at,
        }));
    }
    let p = share.path.clone();
    let entry = s
        .with_db(move |conn| Ok(entry_by_key(conn, &path_key(&p))?.filter(|e| !e.deleted)))
        .await?
        .ok_or(ApiError::Status(StatusCode::NOT_FOUND, "shared file no longer exists"))?;
    Ok(Json(PublicShareInfo {
        name: share.display_name(),
        id: share.id,
        is_dir: false,
        locked: false,
        size: Some(entry.size),
        mtime: Some(entry.mtime),
        expires_at: share.expires_at,
    }))
}

#[derive(Deserialize)]
struct UnlockReq {
    password: String,
}

async fn share_unlock(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<UnlockReq>,
) -> ApiResult<Response> {
    let share = load_share(&s, &id).await?;
    let Some(pw_hash) = &share.password_hash else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let candidate = share_password_hash(&share.id, req.password.trim());
    if !same(&candidate, pw_hash) {
        tokio::time::sleep(Duration::from_millis(800)).await;
        return Err(ApiError::Unauthorized);
    }
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = format!(
        "tide_share_{}={}; Path=/s/{}; HttpOnly; SameSite=Lax; Max-Age={SHARE_COOKIE_AGE}{}",
        share.id,
        share_cookie_value(&share.id, pw_hash),
        share.id,
        if secure { "; Secure" } else { "" }
    );
    Ok(([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}

#[derive(Deserialize)]
struct ShareListQuery {
    #[serde(default)]
    dir: String,
}

#[derive(Serialize)]
struct ShareFileItem {
    name: String,
    size: u64,
    mtime: i64,
}

#[derive(Serialize)]
struct ShareListing {
    dir: String,
    folders: Vec<Folder>,
    files: Vec<ShareFileItem>,
}

fn resolve_inside(root: &str, rel: &str) -> ApiResult<String> {
    let rel = rel.trim_matches('/');
    if rel.is_empty() {
        return Ok(root.to_owned());
    }
    if !valid_path(rel) {
        return Err(ApiError::BadRequest("bad path".into()));
    }
    Ok(if root.is_empty() { rel.to_owned() } else { format!("{root}/{rel}") })
}

async fn share_list(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ShareListQuery>,
) -> ApiResult<Json<ShareListing>> {
    let share = load_share(&s, &id).await?;
    if !share_unlocked(&share, &headers) {
        return Err(ApiError::Unauthorized);
    }
    if !share.is_dir {
        return Err(ApiError::BadRequest("not a folder share".into()));
    }
    let rel = q.dir.trim_matches('/').to_owned();
    let full = resolve_inside(&share.path, &rel)?;
    s.with_db(move |conn| {
        let skip = if full.is_empty() { 0 } else { full.len() + 1 };
        let mut folders: BTreeMap<String, Folder> = BTreeMap::new();
        let mut files = Vec::new();
        for e in files_under(conn, &full)? {
            let rest = &e.path[skip..];
            match rest.split_once('/') {
                Some((name, _)) => {
                    let f = folders
                        .entry(name.to_owned())
                        .or_insert_with(|| Folder { name: name.to_owned(), ..Default::default() });
                    f.files += 1;
                    f.size += e.size;
                    f.mtime = f.mtime.max(e.mtime);
                }
                None => files.push(ShareFileItem { name: rest.to_owned(), size: e.size, mtime: e.mtime }),
            }
        }
        for (name, created) in dav::empty_children(conn, &full)? {
            folders.entry(name.clone()).or_insert(Folder { name, mtime: created, ..Default::default() });
        }
        files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(Json(ShareListing { dir: rel, folders: folders.into_values().collect(), files }))
    })
    .await
}

#[derive(Deserialize)]
struct ShareFileQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    inline: Option<String>,
}

async fn share_file(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ShareFileQuery>,
) -> ApiResult<Response> {
    let share = load_share(&s, &id).await?;
    if !share_unlocked(&share, &headers) {
        return Err(ApiError::Unauthorized);
    }
    let full = if share.is_dir {
        if q.path.trim_matches('/').is_empty() {
            return Err(ApiError::BadRequest("missing file path".into()));
        }
        resolve_inside(&share.path, &q.path)?
    } else {
        share.path.clone()
    };
    let inline = matches!(q.inline.as_deref(), Some("1" | "true"));
    let count_dl = !inline && !headers.contains_key(header::RANGE);
    let sid = share.id.clone();
    let entry: Entry = s
        .with_db(move |conn| {
            let found = entry_by_key(conn, &path_key(&full))?.filter(|e| !e.deleted);
            if found.is_some() && count_dl {
                let _ = conn.execute("UPDATE shares SET downloads = downloads + 1 WHERE id = ?1", [sid]);
            }
            Ok(found)
        })
        .await?
        .ok_or(ApiError::Status(StatusCode::NOT_FOUND, "not found"))?;

    let name = entry.path.rsplit('/').next().unwrap_or("file");
    let mime = content_type(name);
    let disposition = if inline { "inline" } else { "attachment" };
    let mut resp = dav::serve(&s, &entry, mime, &headers, false);
    if let Ok(v) = HeaderValue::from_str(&format!("{disposition}; filename*=UTF-8''{}", percent_encode(name))) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

async fn share_zip(
    State(s): State<Arc<Server>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ShareListQuery>,
) -> ApiResult<Response> {
    let share = load_share(&s, &id).await?;
    if !share_unlocked(&share, &headers) {
        return Err(ApiError::Unauthorized);
    }
    if !share.is_dir {
        return Err(ApiError::BadRequest("not a folder share".into()));
    }
    let rel = q.dir.trim_matches('/').to_owned();
    let full = resolve_inside(&share.path, &rel)?;
    let sid = share.id.clone();
    let entries = s
        .with_db(move |conn| {
            let entries = files_under(conn, &full)?;
            let _ = conn.execute("UPDATE shares SET downloads = downloads + 1 WHERE id = ?1", [sid]);
            Ok(entries)
        })
        .await?;
    if entries.is_empty() {
        return Err(ApiError::Status(StatusCode::NOT_FOUND, "no files to download"));
    }
    let full_dir = resolve_inside(&share.path, &rel)?;
    let skip = if full_dir.is_empty() { 0 } else { full_dir.len() + 1 };
    let items: Vec<ZipItem> = entries
        .into_iter()
        .map(|entry| {
            let name = entry.path[skip..].to_owned();
            ZipItem { name, entry }
        })
        .collect();
    let base_name = if !rel.is_empty() {
        rel.rsplit('/').next().unwrap_or("archive").to_owned()
    } else {
        share.display_name()
    };
    Ok(stream_zip(s, &format!("{base_name}.zip"), items))
}
