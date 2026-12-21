//! WebDAV under `/dav/`: lets other programs (Obsidian, Zotero, rclone, the
//! file managers, one's own services) read and write the files.
//!
//! Each program logs in with a password of its own (HTTP Basic), which may be
//! limited to one folder or to reading, and can be revoked alone. The
//! server's main token is not accepted here.
//!
//! Every write goes through the same commits as the sync clients': it reaches
//! them through the change feed, and replaced or deleted files stay in the
//! history.
//!
//! The index holds files only, so folders exist through the files in them.
//! Empty ones, which WebDAV needs, are kept in `dav_dirs` and are visible
//! here only; a row goes away as soon as a file lands in the folder.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use tide_proto::*;

use crate::web::{PREVIEW_CSP, content_type, percent_encode};
use crate::{ApiError, ApiResult, ENTRY_COLS, Server, commit_in, entry_by_key, now_ms, open_db, row_entry, same, tombstone};

const ROOT: &str = "/dav";
const MAX_XML: usize = 256 * 1024;
/// Most items a `Depth: infinity` listing returns.
const MAX_DEEP: usize = 20_000;
const MAX_LOCK: Duration = Duration::from_secs(3600);
const MAX_LOCKS: usize = 10_000;

pub(crate) fn routes() -> Router<Arc<Server>> {
    Router::new()
        .route("/dav", any(handle))
        .route("/dav/", any(handle))
        .route("/dav/{*path}", any(handle))
}

// ---- Passwords ----

/// The app passwords, in the server's database.
pub struct Passwords(Connection);

pub struct Password {
    pub name: String,
    /// The folder it gives access to; empty for everything.
    pub dir: String,
    pub read_only: bool,
    pub created: i64,
}

impl Passwords {
    /// Opens just the database: safe while the server runs.
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self(open_db(&data_dir.join("tide.db"))?))
    }

    /// Makes a password and returns it; only its hash is kept.
    pub fn add(&self, name: &str, dir: &str, read_only: bool) -> anyhow::Result<String> {
        add_password_in(&self.0, name, dir, read_only)
    }

    pub fn list(&self) -> anyhow::Result<Vec<Password>> {
        list_passwords_in(&self.0)
    }

    pub fn remove(&self, name: &str) -> anyhow::Result<bool> {
        remove_password_in(&self.0, name)
    }
}

pub(crate) fn add_password_in(conn: &Connection, name: &str, dir: &str, read_only: bool) -> anyhow::Result<String> {
    anyhow::ensure!(
        !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "the name may only have letters, digits, '-', '_' and '.'"
    );
    let dir = dir.trim_matches('/');
    anyhow::ensure!(dir.is_empty() || valid_path(dir), "bad folder: {dir}");
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getting random bytes: {e}"))?;
    // 24 letters and digits without look-alikes: 120 bits.
    let letters = b"abcdefghijkmnpqrstuvwxyz23456789";
    let password: String = bytes.iter().map(|b| letters[(b & 31) as usize] as char).collect();
    let added = conn.execute(
        "INSERT OR IGNORE INTO dav_passwords(name, hash, dir, read_only, created) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![name, password_hash(&password), dir, read_only, now_ms()],
    )?;
    anyhow::ensure!(added == 1, "there is already a password named {name}; remove it first");
    Ok(password)
}

pub(crate) fn list_passwords_in(conn: &Connection) -> anyhow::Result<Vec<Password>> {
    let mut stmt = conn.prepare("SELECT name, dir, read_only, created FROM dav_passwords ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok(Password { name: r.get(0)?, dir: r.get(1)?, read_only: r.get(2)?, created: r.get(3)? })
    })?;
    rows.collect::<Result<_, _>>().context("reading the passwords")
}

pub(crate) fn remove_password_in(conn: &Connection, name: &str) -> anyhow::Result<bool> {
    Ok(conn.execute("DELETE FROM dav_passwords WHERE name = ?1", [name])? > 0)
}

/// A plain hash will do: the passwords are random, so there is no guessing.
fn password_hash(password: &str) -> String {
    blake3::Hash::from(blake3::derive_key("tide webdav password v1", password.as_bytes())).to_hex().to_string()
}

/// What a request's password gives access to.
#[derive(Clone)]
struct Access {
    dir: String,
    read_only: bool,
}

async fn login(s: &Arc<Server>, headers: &HeaderMap) -> ApiResult<Access> {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, v)| base64::prelude::BASE64_STANDARD.decode(v.trim()).ok())
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|v| v.split_once(':').map(|(n, p)| (n.to_owned(), p.to_owned())));
    // Clients ask without credentials first, to learn the scheme.
    let Some((name, password)) = given else { return Err(ApiError::Unauthorized) };
    let found = s
        .with_db(move |conn| {
            Ok(conn
                .prepare_cached("SELECT hash, dir, read_only FROM dav_passwords WHERE name = ?1")?
                .query_row([name], |r| Ok((r.get::<_, String>(0)?, Access { dir: r.get(1)?, read_only: r.get(2)? })))
                .optional()?)
        })
        .await?;
    match found {
        Some((hash, access)) if same(&hash, &password_hash(&password)) => Ok(access),
        _ => {
            // Slow down guessing.
            tokio::time::sleep(Duration::from_millis(800)).await;
            Err(ApiError::Unauthorized)
        }
    }
}

// ---- Paths ----

fn fail<T>(code: StatusCode, message: &'static str) -> ApiResult<T> {
    Err(ApiError::Status(code, message))
}

fn depth_of(path: &str) -> usize {
    if path.is_empty() { 0 } else { path.split('/').count() }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || name.is_empty() { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// The first `n` components of `path`.
fn prefix(path: &str, n: usize) -> &str {
    match path.match_indices('/').nth(n.wrapping_sub(1)) {
        _ if n == 0 => "",
        Some((i, _)) => &path[..i],
        None => path,
    }
}

/// Is the key `key` inside the folder with key `dir`?
fn inside(key: &str, dir: &str) -> bool {
    dir.is_empty() && !key.is_empty() || key.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let (hi, lo) = (bytes.next()?, bytes.next()?);
            out.push(((hi as char).to_digit(16)? * 16 + (lo as char).to_digit(16)?) as u8);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

impl Access {
    /// The server path a URL path means: always inside `self.dir`, since
    /// `valid_path` has no `..` and a component cannot hold a slash.
    /// `None` when no file can have that name.
    fn resolve(&self, url_path: &str) -> Option<String> {
        let rest = url_path.strip_prefix(ROOT).filter(|r| r.is_empty() || r.starts_with('/'))?;
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let parts = rest.split('/').map(|c| percent_decode(c).filter(|c| !c.contains('/'))).collect::<Option<Vec<_>>>()?;
        let path = join(&self.dir, &parts.join("/"));
        (path.is_empty() || valid_path(&path)).then_some(path)
    }

    fn href(&self, path: &str, dir: bool) -> String {
        let mut out = ROOT.to_owned();
        for part in path.split('/').filter(|p| !p.is_empty()).skip(depth_of(&self.dir)) {
            out.push('/');
            out.push_str(&percent_encode(part));
        }
        if dir {
            out.push('/');
        }
        out
    }

    /// The path a write to `path` goes to: spelled like the file or folder
    /// already there (names differing in case only are one file to clients).
    /// Refuses the root and a missing or impossible parent folder.
    fn target(&self, conn: &Connection, path: &str) -> ApiResult<(String, Option<Node>)> {
        if path_key(path) == path_key(&self.dir) {
            return fail(StatusCode::FORBIDDEN, "not possible on the root folder");
        }
        let node = find(conn, self, path)?;
        if let Some(n) = &node {
            return Ok((n.path().to_owned(), node));
        }
        match find(conn, self, parent(path))? {
            Some(Node::Dir { path: p, .. }) => Ok((join(&p, name_of(path)), None)),
            _ => fail(StatusCode::CONFLICT, "the parent folder does not exist"),
        }
    }
}

// ---- The tree ----

enum Node {
    File(Entry),
    Dir { path: String, mtime: i64 },
}

impl Node {
    fn path(&self) -> &str {
        match self {
            Node::File(e) => &e.path,
            Node::Dir { path, .. } => path,
        }
    }
}

/// The bounds (exclusive) of the keys inside a folder. `0` follows `/`.
fn key_range(dir_key: &str) -> (String, String) {
    if dir_key.is_empty() { (String::new(), "\u{10FFFF}".into()) } else { (format!("{dir_key}/"), format!("{dir_key}0")) }
}

fn find(conn: &Connection, access: &Access, path: &str) -> ApiResult<Option<Node>> {
    let key = path_key(path);
    if !path.is_empty()
        && let Some(e) = entry_by_key(conn, &key)?.filter(|e| !e.deleted)
    {
        return Ok(Some(Node::File(e)));
    }
    let (from, to) = key_range(&key);
    let (some_file, mtime): (Option<String>, Option<i64>) = conn
        .prepare_cached("SELECT min(path), max(mtime) FROM files WHERE deleted = 0 AND key > ?1 AND key < ?2")?
        .query_row([&from, &to], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let kept: Option<(String, i64)> = conn
        .prepare_cached("SELECT path, created FROM dav_dirs WHERE key = ?1 OR (key > ?2 AND key < ?3) ORDER BY key LIMIT 1")?
        .query_row([&key, &from, &to], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let depth = depth_of(path);
    Ok(match (some_file, kept) {
        (Some(p), _) => Some(Node::Dir { path: prefix(&p, depth).to_owned(), mtime: mtime.unwrap_or(0) }),
        (None, Some((p, created))) => Some(Node::Dir { path: prefix(&p, depth).to_owned(), mtime: created }),
        // The root is always there.
        (None, None) if key == path_key(&access.dir) => Some(Node::Dir { path: path.to_owned(), mtime: 0 }),
        _ => None,
    })
}

/// The live files in the folder with key `dir_key`, at any depth.
fn files_in(conn: &Connection, dir_key: &str) -> ApiResult<Vec<Entry>> {
    let (from, to) = key_range(dir_key);
    let mut stmt =
        conn.prepare_cached(&format!("SELECT {ENTRY_COLS} FROM files WHERE deleted = 0 AND key > ?1 AND key < ?2 ORDER BY key"))?;
    Ok(stmt.query_map([&from, &to], row_entry)?.collect::<Result<_, _>>()?)
}

/// The kept empty folders at `dir_key` and inside it.
fn empty_dirs_in(conn: &Connection, dir_key: &str) -> ApiResult<Vec<(String, i64)>> {
    let (from, to) = key_range(dir_key);
    let mut stmt = conn.prepare_cached("SELECT path, created FROM dav_dirs WHERE key = ?1 OR (key > ?2 AND key < ?3) ORDER BY key")?;
    Ok(stmt.query_map([dir_key, &from, &to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
}

fn keep_dir(conn: &Connection, path: &str) -> ApiResult<()> {
    conn.execute("INSERT OR IGNORE INTO dav_dirs(key, path, created) VALUES (?1, ?2, ?3)", params![path_key(path), path, now_ms()])?;
    Ok(())
}

/// A file now lives at `key`: the folders above it exist by themselves.
pub(crate) fn forget_empty_parents(conn: &Connection, key: &str) -> ApiResult<()> {
    let mut stmt = conn.prepare_cached("DELETE FROM dav_dirs WHERE key = ?1")?;
    let mut dir = parent(key);
    while !dir.is_empty() {
        stmt.execute([dir])?;
        dir = parent(dir);
    }
    Ok(())
}

/// Removes a file or a folder with everything in it (files go to the trash).
/// The parent folder stays, even if this empties it.
fn remove_node(tx: &Connection, access: &Access, node: &Node) -> ApiResult<i64> {
    let key = path_key(node.path());
    let mut last = 0;
    match node {
        Node::File(e) => last = tombstone(tx, e)?,
        Node::Dir { .. } => {
            for e in files_in(tx, &key)? {
                last = tombstone(tx, &e)?;
            }
            let (from, to) = key_range(&key);
            tx.execute("DELETE FROM dav_dirs WHERE key = ?1 OR (key > ?2 AND key < ?3)", [&key, &from, &to])?;
        }
    }
    let up = parent(node.path());
    if !up.is_empty() && find(tx, access, up)?.is_none() {
        keep_dir(tx, up)?;
    }
    Ok(last)
}

struct Item {
    path: String,
    dir: bool,
    size: u64,
    mtime: i64,
    etag: String,
}

fn etag(hash: &str) -> String {
    format!("\"{}\"", &hash[..hash.len().min(32)])
}

impl Item {
    fn file(path: String, size: u64, mtime: i64, hash: &str) -> Self {
        Item { path, dir: false, size, mtime, etag: etag(hash) }
    }

    fn dir(path: String, mtime: i64) -> Self {
        Item { path, dir: true, size: 0, mtime, etag: String::new() }
    }
}

/// What is in a folder: its children, or everything below it.
fn list(conn: &Connection, dir: &str, deep: bool) -> ApiResult<Vec<Item>> {
    let key = path_key(dir);
    let base = depth_of(dir);
    let mut items: BTreeMap<String, Item> = BTreeMap::new();
    // Every folder between `dir` and `path` (which is itself one if `is_dir`).
    let add_dirs = |items: &mut BTreeMap<String, Item>, path: &str, is_dir: bool, mtime: i64| {
        let all = depth_of(path) - usize::from(!is_dir);
        for n in base + 1..=if deep { all } else { all.min(base + 1) } {
            let p = prefix(path, n);
            let item = items.entry(path_key(p)).or_insert_with(|| Item::dir(p.to_owned(), mtime));
            item.mtime = item.mtime.max(mtime);
        }
    };
    let (from, to) = key_range(&key);
    let mut stmt =
        conn.prepare_cached("SELECT path, size, mtime, hash FROM files WHERE deleted = 0 AND key > ?1 AND key < ?2 ORDER BY key")?;
    let mut rows = stmt.query([&from, &to])?;
    while let Some(r) = rows.next()? {
        let (path, mtime): (String, i64) = (r.get(0)?, r.get(2)?);
        add_dirs(&mut items, &path, false, mtime);
        if deep || depth_of(&path) == base + 1 {
            let item = Item::file(path, r.get::<_, i64>(1)? as u64, mtime, &r.get::<_, String>(3)?);
            items.insert(path_key(&item.path), item);
        }
        if deep && items.len() > MAX_DEEP {
            return fail(StatusCode::FORBIDDEN, "too many files for Depth: infinity; list folder by folder");
        }
    }
    for (path, created) in empty_dirs_in(conn, &key)? {
        if path_key(&path) != key {
            add_dirs(&mut items, &path, true, created);
        }
    }
    Ok(items.into_values().collect())
}

// ---- Locks ----

pub(crate) type Locks = HashMap<String, Lock>;

#[derive(Clone)]
pub(crate) struct Lock {
    token: String,
    path: String,
    /// Covers everything inside the folder too.
    deep: bool,
    owner: String,
    timeout: Duration,
    expires: Instant,
}

/// What a write touches, for finding the locks in its way.
#[derive(Clone, Copy, PartialEq)]
enum Touch {
    /// The content of one file.
    Content,
    /// The resource, all that is inside it, and its place in its parent.
    Tree,
}

impl Server {
    /// The locks covering `path`.
    fn locks_on(&self, path: &str) -> Vec<Lock> {
        let key = path_key(path);
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, l| l.expires > Instant::now());
        locks
            .values()
            .filter(|l| {
                let k = path_key(&l.path);
                k == key || l.deep && inside(&key, &k)
            })
            .cloned()
            .collect()
    }

    /// Fails with 423 if a lock whose token is not among `tokens` is in the
    /// way of a write to `path`.
    fn check_locks(&self, path: &str, touch: Touch, tokens: &[String]) -> ApiResult<()> {
        let mut blocking = self.locks_on(path);
        if touch == Touch::Tree {
            let key = path_key(path);
            let up = path_key(parent(path));
            let locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            blocking.extend(
                locks
                    .values()
                    .filter(|l| {
                        let k = path_key(&l.path);
                        inside(&k, &key) || k == up
                    })
                    .cloned(),
            );
        }
        if blocking.iter().all(|l| tokens.contains(&l.token)) { Ok(()) } else { fail(StatusCode::LOCKED, "locked by another program") }
    }

    /// Drops the locks on what was at `path`.
    fn drop_locks(&self, path: &str) {
        let key = path_key(path);
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, l| {
            let k = path_key(&l.path);
            k != key && !inside(&k, &key)
        });
    }
}

#[derive(Debug, PartialEq)]
enum Cond {
    Token(String),
    Etag(String),
}

/// The `If` header: alternatives, each a list of (wanted, condition). `None`
/// if malformed. `tagged` says the lists name the resources they are about.
#[derive(Debug, Default, PartialEq)]
struct IfHeader {
    lists: Vec<Vec<(bool, Cond)>>,
    tagged: bool,
}

fn parse_if(text: &str) -> Option<IfHeader> {
    let mut out = IfHeader::default();
    let mut rest = text.trim_start();
    let mut list: Option<Vec<(bool, Cond)>> = None;
    let mut wanted = true;
    while let Some(c) = rest.chars().next() {
        let upto = |end: &str| rest[1..].find(end).map(|i| (rest[1..1 + i].to_owned(), &rest[1 + i + end.len()..]));
        match (c, &mut list) {
            ('(', None) => {
                list = Some(Vec::new());
                rest = &rest[1..];
            }
            (')', Some(_)) => {
                out.lists.push(list.take()?);
                rest = &rest[1..];
            }
            ('<', None) => {
                out.tagged = true;
                rest = upto(">")?.1;
            }
            ('<', Some(l)) => {
                let (token, after) = upto(">")?;
                l.push((std::mem::replace(&mut wanted, true), Cond::Token(token)));
                rest = after;
            }
            ('[', Some(l)) => {
                let (tag, after) = upto("]")?;
                l.push((std::mem::replace(&mut wanted, true), Cond::Etag(tag)));
                rest = after;
            }
            ('N' | 'n', Some(_)) if rest.get(..3).is_some_and(|w| w.eq_ignore_ascii_case("not")) => {
                wanted = false;
                rest = &rest[3..];
            }
            _ => return None,
        }
        rest = rest.trim_start();
    }
    (list.is_none() && !out.lists.is_empty()).then_some(out)
}

/// A request's conditions on what it is about to change.
struct Conditions {
    tokens: Vec<String>,
    if_header: Option<IfHeader>,
    if_match: Option<String>,
    if_none_match: Option<String>,
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim)
}

/// Does an `If-Match`/`If-None-Match` list name `etag` (the resource's, if
/// it exists)?
fn names_etag(list: &str, etag: Option<&str>) -> bool {
    let Some(etag) = etag else { return false };
    list == "*" || list.split(',').any(|t| t.trim().trim_start_matches("W/") == etag)
}

impl Conditions {
    fn of(headers: &HeaderMap) -> ApiResult<Self> {
        let if_header = match text(headers, "if") {
            Some(t) => Some(parse_if(t).ok_or_else(|| ApiError::BadRequest("bad If header".into()))?),
            None => None,
        };
        let tokens = if_header
            .iter()
            .flat_map(|h| h.lists.iter().flatten())
            .filter_map(|(wanted, c)| match c {
                Cond::Token(t) if *wanted => Some(t.clone()),
                _ => None,
            })
            .collect();
        let own = |name| text(headers, name).map(str::to_owned);
        Ok(Self { tokens, if_header, if_match: own("if-match"), if_none_match: own("if-none-match") })
    }

    /// Fails unless `node`, now at `path`, is as the request expects.
    fn check(&self, s: &Server, path: &str, node: Option<&Node>) -> ApiResult<()> {
        let tag = match node {
            Some(Node::File(e)) => Some(etag(&e.hash)),
            Some(Node::Dir { .. }) => Some(String::new()),
            None => None,
        };
        let tag = tag.as_deref();
        let mut ok = self.if_match.as_deref().is_none_or(|l| names_etag(l, tag))
            && !self.if_none_match.as_deref().is_some_and(|l| names_etag(l, tag));
        // Tagged lists may be about other resources: they only submit tokens.
        if let Some(h) = self.if_header.as_ref().filter(|h| !h.tagged) {
            let locks = s.locks_on(path);
            ok &= h.lists.iter().any(|list| {
                list.iter().all(|(wanted, c)| {
                    *wanted
                        == match c {
                            Cond::Token(t) => locks.iter().any(|l| l.token == *t),
                            Cond::Etag(t) => names_etag(t, tag),
                        }
                })
            });
        }
        if ok { Ok(()) } else { fail(StatusCode::PRECONDITION_FAILED, "the file is not in the expected state") }
    }
}

// ---- XML ----

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Not allowed in XML at all.
            '\0'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// A property name: namespace and local name.
type Prop = (String, String);

fn prop_name(node: roxmltree::Node) -> Prop {
    (node.tag_name().namespace().unwrap_or("").to_owned(), node.tag_name().name().to_owned())
}

fn empty_element((ns, name): &Prop) -> String {
    match ns.as_str() {
        "DAV:" => format!("<D:{name}/>"),
        "" => format!("<{name} xmlns=\"\"/>"),
        ns => format!("<x:{name} xmlns:x=\"{}\"/>", escape(ns)),
    }
}

const XML: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";

fn xml_response(code: StatusCode, body: String) -> Response {
    (code, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response()
}

async fn xml_body(body: Body) -> ApiResult<String> {
    let bytes = axum::body::to_bytes(body, MAX_XML).await.map_err(|_| ApiError::BadRequest("bad request body".into()))?;
    String::from_utf8(bytes.to_vec()).map_err(|_| ApiError::BadRequest("the body is not UTF-8".into()))
}

/// Parses a request body (documents with a DTD are refused by the parser).
fn parse_xml(text: &str) -> ApiResult<roxmltree::Document<'_>> {
    roxmltree::Document::parse(text).map_err(|e| ApiError::BadRequest(format!("bad XML: {e}")))
}

fn http_date(ms: i64) -> String {
    // The format has four-digit years only.
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(ms.clamp(0, 253_402_300_799_000) as u64))
}

fn active_lock(access: &Access, l: &Lock) -> String {
    format!(
        "<D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>{}</D:depth>\
         <D:owner>{}</D:owner><D:timeout>Second-{}</D:timeout><D:locktoken><D:href>{}</D:href></D:locktoken>\
         <D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock>",
        if l.deep { "infinity" } else { "0" },
        escape(&l.owner),
        l.timeout.as_secs(),
        l.token,
        access.href(&l.path, false),
    )
}

const PROPS: [&str; 8] = [
    "resourcetype",
    "displayname",
    "getlastmodified",
    "getcontentlength",
    "getcontenttype",
    "getetag",
    "supportedlock",
    "lockdiscovery",
];

/// The value of one of [`PROPS`], as XML; `None` if the item has none.
fn prop_value(s: &Server, access: &Access, item: &Item, name: &str) -> Option<String> {
    Some(match name {
        "resourcetype" => if item.dir { "<D:collection/>" } else { "" }.into(),
        "displayname" => escape(name_of(&item.path)),
        "getlastmodified" => http_date(item.mtime),
        "getcontentlength" if !item.dir => item.size.to_string(),
        "getcontenttype" if !item.dir => content_type(&item.path).into(),
        "getetag" if !item.dir => escape(&item.etag),
        "supportedlock" => {
            "<D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>".into()
        }
        "lockdiscovery" => s.locks_on(&item.path).iter().map(|l| active_lock(access, l)).collect(),
        _ => return None,
    })
}

enum Wanted {
    All,
    Names,
    These(Vec<Prop>),
}

fn write_item(out: &mut String, s: &Server, access: &Access, item: &Item, wanted: &Wanted) {
    let mut found = String::new();
    let mut missing = String::new();
    match wanted {
        Wanted::These(props) => {
            for p in props {
                match (p.0 == "DAV:").then(|| prop_value(s, access, item, &p.1)).flatten() {
                    Some(v) => _ = write!(found, "<D:{0}>{v}</D:{0}>", p.1),
                    None => missing.push_str(&empty_element(p)),
                }
            }
        }
        Wanted::All | Wanted::Names => {
            for name in PROPS {
                if let Some(v) = prop_value(s, access, item, name) {
                    let v = if matches!(wanted, Wanted::Names) { String::new() } else { v };
                    _ = write!(found, "<D:{name}>{v}</D:{name}>");
                }
            }
        }
    }
    _ = write!(out, "<D:response><D:href>{}</D:href>", access.href(&item.path, item.dir));
    if !found.is_empty() || missing.is_empty() {
        _ = write!(out, "<D:propstat><D:prop>{found}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
    }
    if !missing.is_empty() {
        _ = write!(out, "<D:propstat><D:prop>{missing}</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
    }
    out.push_str("</D:response>\n");
}

// ---- Methods ----

async fn handle(State(s): State<Arc<Server>>, req: Request) -> Response {
    let result = async {
        let access = login(&s, req.headers()).await?;
        dispatch(&s, access, req).await
    }
    .await;
    match result {
        Ok(resp) => resp,
        Err(e) => {
            let mut resp = e.into_response();
            if resp.status() == StatusCode::UNAUTHORIZED {
                resp.headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Tide\", charset=\"UTF-8\""));
            }
            resp
        }
    }
}

async fn dispatch(s: &Arc<Server>, access: Access, req: Request) -> ApiResult<Response> {
    let method = req.method().as_str().to_owned();
    const READS: &str = "OPTIONS, GET, HEAD, PROPFIND";
    const ALL: &str = "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE, MKCOL, COPY, MOVE, PROPPATCH, LOCK, UNLOCK";
    let allow = if access.read_only { READS } else { ALL };
    let writes = match method.as_str() {
        "OPTIONS" => {
            let headers = [("allow", allow), ("dav", if access.read_only { "1" } else { "1, 2" }), ("ms-author-via", "DAV")];
            return Ok((headers, StatusCode::OK).into_response());
        }
        "GET" | "HEAD" | "PROPFIND" => false,
        "PUT" | "DELETE" | "MKCOL" | "COPY" | "MOVE" | "PROPPATCH" | "LOCK" | "UNLOCK" => true,
        _ => return Ok((StatusCode::METHOD_NOT_ALLOWED, [("allow", allow)]).into_response()),
    };
    if writes && access.read_only {
        return fail(StatusCode::FORBIDDEN, "this password only allows reading");
    }
    let Some(path) = access.resolve(req.uri().path()) else {
        return if matches!(method.as_str(), "PUT" | "MKCOL" | "LOCK") {
            Err(ApiError::BadRequest("this name cannot be synced to Windows".into()))
        } else {
            fail(StatusCode::NOT_FOUND, "not found")
        };
    };
    let (parts, body) = req.into_parts();
    let headers = parts.headers;
    match method.as_str() {
        "GET" | "HEAD" => get(s, access, path, &headers, method == "HEAD").await,
        "PROPFIND" => propfind(s, access, path, &headers, body).await,
        "PUT" => put(s, access, path, &headers, body).await,
        "DELETE" => delete(s, access, path, &headers).await,
        "MKCOL" => mkcol(s, access, path, &headers, body).await,
        "COPY" | "MOVE" => transfer(s, access, path, &headers, method == "MOVE").await,
        "PROPPATCH" => proppatch(s, access, path, body).await,
        "LOCK" => lock(s, access, path, &headers, body).await,
        _ => unlock(s, path, &headers).await,
    }
}

/// The one range a `Range` header asks for. `None`: send everything (no
/// range, several, or not understood). `Some(None)`: outside the file.
fn parse_range(value: &str, size: u64) -> Option<Option<std::ops::Range<u64>>> {
    let (from, to) = value.strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = (from.trim(), to.trim());
    let range = if from.is_empty() {
        size.saturating_sub(to.parse().ok()?)..size
    } else {
        let from: u64 = from.parse().ok()?;
        let to = if to.is_empty() { u64::MAX } else { to.parse().ok()? };
        if to < from {
            return None;
        }
        from..to.saturating_add(1).min(size)
    };
    Some((range.start < range.end).then_some(range))
}

/// A file's content as `headers` ask for it: all of it, a range, or nothing if
/// the client has it already.
pub(crate) fn serve(s: &Server, entry: &Entry, mime: &'static str, headers: &HeaderMap, head: bool) -> Response {
    let tag = etag(&entry.hash);
    let mut resp = if text(headers, "if-none-match").is_some_and(|l| names_etag(l, Some(&tag))) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let range = text(headers, "range")
            .filter(|_| text(headers, "if-range").is_none_or(|t| t == tag))
            .and_then(|r| parse_range(r, entry.size));
        let (code, range) = match range {
            Some(None) => {
                let all = format!("bytes */{}", entry.size);
                return (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, all)]).into_response();
            }
            Some(Some(r)) => (StatusCode::PARTIAL_CONTENT, r),
            None => (StatusCode::OK, 0..entry.size),
        };
        let length = range.end - range.start;
        let content_range = format!("bytes {}-{}/{}", range.start, range.end.saturating_sub(1), entry.size);
        let mut resp = (code, if head { Body::empty() } else { s.content(entry, range) }).into_response();
        let h = resp.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if code == StatusCode::PARTIAL_CONTENT
            && let Ok(v) = HeaderValue::from_str(&content_range)
        {
            h.insert(header::CONTENT_RANGE, v);
        }
        h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        // Files must not run scripts with the web UI's cookie (an SVG or HTML
        // file opened in the browser would). Not for PDFs: browsers refuse to
        // show them in a sandbox, and their viewers run apart from the page.
        if mime != "application/pdf" {
            h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(PREVIEW_CSP));
        }
        resp
    };
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    if let (Ok(tag), Ok(date)) = (HeaderValue::from_str(&tag), HeaderValue::from_str(&http_date(entry.mtime))) {
        h.insert(header::ETAG, tag);
        h.insert(header::LAST_MODIFIED, date);
    }
    resp
}

async fn get(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap, head: bool) -> ApiResult<Response> {
    let node = s.with_db(move |conn| find(conn, &access, &path)).await?;
    let entry = match node {
        Some(Node::File(e)) => e,
        Some(Node::Dir { .. }) if head => return Ok(StatusCode::OK.into_response()),
        Some(Node::Dir { .. }) => {
            return Ok((StatusCode::METHOD_NOT_ALLOWED, "This is a WebDAV folder: open it with a WebDAV client.\n").into_response());
        }
        None => return fail(StatusCode::NOT_FOUND, "not found"),
    };
    let tag = etag(&entry.hash);
    if text(headers, "if-match").is_some_and(|l| !names_etag(l, Some(&tag))) {
        return fail(StatusCode::PRECONDITION_FAILED, "the file has changed");
    }
    Ok(serve(s, &entry, content_type(name_of(&entry.path)), headers, head))
}

async fn propfind(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap, body: Body) -> ApiResult<Response> {
    let depth = text(headers, "depth").unwrap_or("infinity").to_ascii_lowercase();
    if !matches!(depth.as_str(), "0" | "1" | "infinity") {
        return Err(ApiError::BadRequest("bad Depth".into()));
    }
    let body = xml_body(body).await?;
    let wanted = if body.trim().is_empty() {
        Wanted::All
    } else {
        let doc = parse_xml(&body)?;
        let root = doc.root_element();
        if prop_name(root) != ("DAV:".into(), "propfind".into()) {
            return Err(ApiError::BadRequest("expected a propfind element".into()));
        }
        let child = |name: &str| root.children().find(|c| c.has_tag_name(("DAV:", name)));
        if let Some(p) = child("prop") {
            Wanted::These(p.children().filter(|c| c.is_element()).map(prop_name).collect())
        } else if child("propname").is_some() {
            Wanted::Names
        } else if child("allprop").is_some() {
            Wanted::All
        } else {
            return Err(ApiError::BadRequest("empty propfind".into()));
        }
    };
    let (s2, access2) = (s.clone(), access.clone());
    let items = s
        .with_db(move |conn| {
            Ok(match find(conn, &access2, &path)? {
                None => return fail(StatusCode::NOT_FOUND, "not found"),
                Some(Node::File(e)) => vec![Item::file(e.path, e.size, e.mtime, &e.hash)],
                Some(Node::Dir { path, mtime }) => {
                    let inner = if depth == "0" { Vec::new() } else { list(conn, &path, depth == "infinity")? };
                    let mut items = vec![Item::dir(path, mtime)];
                    items.extend(inner);
                    items
                }
            })
        })
        .await?;
    let mut out = format!("{XML}<D:multistatus xmlns:D=\"DAV:\">\n");
    for item in &items {
        write_item(&mut out, &s2, &access, item, &wanted);
    }
    out.push_str("</D:multistatus>\n");
    Ok(xml_response(StatusCode::MULTI_STATUS, out))
}

async fn put(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap, body: Body) -> ApiResult<Response> {
    if headers.contains_key(header::CONTENT_RANGE) {
        return Err(ApiError::BadRequest("partial uploads are not supported".into()));
    }
    // What ownCloud/Nextcloud clients (rclone among them) send to keep the
    // file's date: Unix seconds.
    let mtime = text(headers, "x-oc-mtime")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| (0.0..253_402_300_799.0).contains(v))
        .map(|v| (v * 1000.0) as i64);
    let cond = Arc::new(Conditions::of(headers)?);

    // Checked before receiving the body, and again when committing it.
    let check = {
        let s = s.clone();
        move |conn: &Connection| -> ApiResult<(String, bool)> {
            let (path, node) = access.target(conn, &path)?;
            if matches!(node, Some(Node::Dir { .. })) {
                return fail(StatusCode::METHOD_NOT_ALLOWED, "there is a folder with this name");
            }
            cond.check(&s, &path, node.as_ref())?;
            s.check_locks(&path, if node.is_some() { Touch::Content } else { Touch::Tree }, &cond.tokens)?;
            Ok((path, node.is_none()))
        }
    };
    let first = check.clone();
    s.with_db(move |conn| first(conn)).await?;
    let content = s.ingest(body).await?;
    let tag = etag(&content.hash);
    let (version, created) = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let (path, created) = check(&tx)?;
            let version = commit_in(&tx, &content.commit_as(path, mtime.unwrap_or_else(now_ms)), true)?;
            tx.commit()?;
            Ok((version, created))
        })
        .await?;
    s.publish(version);
    let mut resp = if created { StatusCode::CREATED } else { StatusCode::NO_CONTENT }.into_response();
    if let Ok(tag) = HeaderValue::from_str(&tag) {
        resp.headers_mut().insert(header::ETAG, tag);
    }
    if mtime.is_some() {
        resp.headers_mut().insert("x-oc-mtime", HeaderValue::from_static("accepted"));
    }
    Ok(resp)
}

async fn delete(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap) -> ApiResult<Response> {
    let cond = Conditions::of(headers)?;
    let s2 = s.clone();
    let last = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let Some(node) = find(&tx, &access, &path)? else { return fail(StatusCode::NOT_FOUND, "not found") };
            let (path, _) = access.target(&tx, &path)?;
            cond.check(&s2, &path, Some(&node))?;
            s2.check_locks(&path, Touch::Tree, &cond.tokens)?;
            let last = remove_node(&tx, &access, &node)?;
            tx.commit()?;
            s2.drop_locks(&path);
            Ok(last)
        })
        .await?;
    s.publish(last);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn mkcol(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap, body: Body) -> ApiResult<Response> {
    if !xml_body(body).await?.is_empty() {
        return fail(StatusCode::UNSUPPORTED_MEDIA_TYPE, "MKCOL takes no body");
    }
    let cond = Conditions::of(headers)?;
    let s2 = s.clone();
    s.with_db(move |conn| {
        let tx = conn.transaction()?;
        if find(&tx, &access, &path)?.is_some() {
            return fail(StatusCode::METHOD_NOT_ALLOWED, "already exists");
        }
        let (path, _) = access.target(&tx, &path)?;
        s2.check_locks(&path, Touch::Tree, &cond.tokens)?;
        keep_dir(&tx, &path)?;
        tx.commit()?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::CREATED.into_response())
}

/// The path in a `Destination` header. Its scheme is ignored (a proxy ends
/// TLS before us), and so is its port (the proxy may not pass it on).
fn destination(access: &Access, headers: &HeaderMap) -> ApiResult<String> {
    let bad = || ApiError::BadRequest("bad Destination".into());
    let uri: Uri = text(headers, "destination").ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let host = text(headers, "host").and_then(|h| h.parse::<axum::http::uri::Authority>().ok());
    if let (Some(to), Some(ours)) = (uri.host(), &host)
        && !to.eq_ignore_ascii_case(ours.host())
    {
        return fail(StatusCode::BAD_GATEWAY, "the destination is on another server");
    }
    if !uri.path().starts_with(ROOT) {
        return fail(StatusCode::BAD_GATEWAY, "the destination is outside the WebDAV folder");
    }
    access.resolve(uri.path()).ok_or_else(|| ApiError::BadRequest("this name cannot be synced to Windows".into()))
}

/// COPY and MOVE. File contents stay where they are: only the index changes.
async fn transfer(s: &Arc<Server>, access: Access, from: String, headers: &HeaderMap, is_move: bool) -> ApiResult<Response> {
    let to = destination(&access, headers)?;
    let how = How {
        is_move,
        overwrite: !text(headers, "overwrite").is_some_and(|v| v.eq_ignore_ascii_case("f")),
        shallow: !is_move && text(headers, "depth") == Some("0"),
    };
    let cond = Conditions::of(headers)?;
    let s2 = s.clone();
    let (last, created) = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let done = transfer_in(&s2, &tx, &access, &from, &to, how, &cond)?;
            tx.commit()?;
            if is_move {
                s2.drop_locks(&done.from);
            }
            if done.replaced {
                s2.drop_locks(&done.to);
            }
            Ok((done.last, !done.replaced))
        })
        .await?;
    s.publish(last);
    Ok(if created { StatusCode::CREATED } else { StatusCode::NO_CONTENT }.into_response())
}

#[derive(Clone, Copy)]
struct How {
    is_move: bool,
    /// Replace what is at the destination.
    overwrite: bool,
    /// Copy a folder without what is in it.
    shallow: bool,
}

struct Transferred {
    /// Where it was and where it is now, spelled as stored.
    from: String,
    to: String,
    /// Something was at the destination.
    replaced: bool,
    last: i64,
}

/// A copy or move inside the caller's transaction.
fn transfer_in(s: &Server, tx: &Connection, access: &Access, from: &str, to: &str, how: How, cond: &Conditions) -> ApiResult<Transferred> {
    let How { is_move, overwrite, shallow } = how;
    let Some(node) = find(tx, access, from)? else { return fail(StatusCode::NOT_FOUND, "not found") };
    let from = node.path().to_owned();
    let (from_key, to_key) = (path_key(&from), path_key(to));
    if from_key == path_key(&access.dir) {
        return fail(StatusCode::FORBIDDEN, "not possible on the root folder");
    }
    // Renaming `a` to `A` finds itself at the destination.
    let recase = is_move && from_key == to_key && name_of(&from) != name_of(to);
    if from_key == to_key && !recase {
        return fail(StatusCode::FORBIDDEN, "the source and the destination are the same");
    }
    if inside(&to_key, &from_key) || inside(&from_key, &to_key) {
        return fail(StatusCode::FORBIDDEN, "one of the two contains the other");
    }
    let (to, there) = if recase {
        (join(parent(&from), name_of(to)), None)
    } else {
        let (canonical, there) = access.target(tx, to)?;
        // The new name is spelled as asked, its folder as it is.
        (join(parent(&canonical), name_of(to)), there)
    };
    cond.check(s, &from, Some(&node))?;
    if is_move {
        s.check_locks(&from, Touch::Tree, &cond.tokens)?;
    }
    s.check_locks(&to, Touch::Tree, &cond.tokens)?;
    if there.is_some() && !overwrite {
        return fail(StatusCode::PRECONDITION_FAILED, "the destination exists");
    }

    let (files, dirs) = match &node {
        Node::File(e) => (vec![e.clone()], Vec::new()),
        Node::Dir { .. } if shallow => (Vec::new(), Vec::new()),
        Node::Dir { .. } => (files_in(tx, &from_key)?, empty_dirs_in(tx, &from_key)?),
    };
    let mut last = 0;
    if let Some(old) = &there {
        // A file over a file becomes its next version instead.
        if !matches!((old, &node), (Node::File(_), Node::File(_))) {
            last = remove_node(tx, access, old)?;
        }
    }
    if is_move && !recase {
        last = last.max(remove_node(tx, access, &node)?);
    } else if recase {
        let (a, b) = key_range(&from_key);
        tx.execute("DELETE FROM dav_dirs WHERE key = ?1 OR (key > ?2 AND key < ?3)", [&from_key, &a, &b])?;
    }
    let depth = depth_of(&from);
    let moved = |path: &str| join(&to, path[prefix(path, depth).len()..].trim_start_matches('/'));
    if matches!(node, Node::Dir { .. }) && files.is_empty() && dirs.is_empty() {
        keep_dir(tx, &to)?;
    }
    for (path, _) in &dirs {
        keep_dir(tx, &moved(path))?;
    }
    for e in files {
        let req = CommitReq { path: moved(&e.path), base_version: None, size: e.size, mtime: e.mtime, hash: e.hash, chunks: e.chunks };
        last = last.max(commit_in(tx, &req, true)?);
    }
    Ok(Transferred { from, to, replaced: there.is_some(), last })
}

// ---- For the web page ----
//
// The web page works on the whole tree with the main token, through the same
// folders, moves and locks as WebDAV. Its messages are for people.

const EVERYTHING: Access = Access { dir: String::new(), read_only: false };

fn no_conditions() -> Conditions {
    Conditions { tokens: Vec::new(), if_header: None, if_match: None, if_none_match: None }
}

/// The page's own message for an error of the shared code.
fn for_people(e: ApiError) -> ApiError {
    let ApiError::Status(code, message) = e else { return e };
    let said = match message {
        "not found" => "找不到它，可能已被删除或移走",
        "the parent folder does not exist" => "目标文件夹不存在",
        "the destination exists" => "那里已经有同名的文件或文件夹",
        "one of the two contains the other" => "不能把文件夹移到它自己里面",
        "the source and the destination are the same" => "位置和名字都没有变",
        "not possible on the root folder" => "不能对最外层文件夹这样做",
        "locked by another program" => "它正被其他程序（WebDAV）锁定，稍后再试",
        m => m,
    };
    ApiError::Status(code, said)
}

/// A new empty folder at `path`; its parent must exist.
pub(crate) fn make_dir(s: &Server, tx: &Connection, path: &str) -> ApiResult<String> {
    (|| {
        if find(tx, &EVERYTHING, path)?.is_some() {
            return fail(StatusCode::CONFLICT, "the destination exists");
        }
        let (path, _) = EVERYTHING.target(tx, path)?;
        s.check_locks(&path, Touch::Tree, &[])?;
        keep_dir(tx, &path)?;
        Ok(path)
    })()
    .map_err(for_people)
}

/// Moves or renames a file or folder; nothing is replaced. The last version.
pub(crate) fn move_path(s: &Server, tx: &Connection, from: &str, to: &str) -> ApiResult<i64> {
    let how = How { is_move: true, overwrite: false, shallow: false };
    let done = transfer_in(s, tx, &EVERYTHING, from, to, how, &no_conditions()).map_err(|e| match e {
        ApiError::Status(StatusCode::PRECONDITION_FAILED, m) => for_people(ApiError::Status(StatusCode::CONFLICT, m)),
        e => for_people(e),
    })?;
    Ok(done.last)
}

/// Removes a file, or a folder with all in it (`dir`). The files removed and
/// the last version; nothing removed if it is not there.
pub(crate) fn remove_path(s: &Server, tx: &Connection, path: &str, dir: bool) -> ApiResult<(u64, i64)> {
    let node = match find(tx, &EVERYTHING, path)? {
        Some(n @ Node::Dir { .. }) if dir => n,
        Some(n @ Node::File(_)) if !dir => n,
        _ => return Ok((0, 0)),
    };
    let path = node.path().to_owned();
    s.check_locks(&path, Touch::Tree, &[]).map_err(for_people)?;
    let files = match &node {
        Node::File(_) => 1,
        Node::Dir { .. } => files_in(tx, &path_key(&path))?.len() as u64,
    };
    let last = remove_node(tx, &EVERYTHING, &node)?;
    Ok((files, last))
}

/// Is there a folder at `path`?
pub(crate) fn is_dir(conn: &Connection, path: &str) -> ApiResult<bool> {
    Ok(matches!(find(conn, &EVERYTHING, path)?, Some(Node::Dir { .. })))
}

/// The names of the empty folders kept right inside `dir`, with their dates.
pub(crate) fn empty_children(conn: &Connection, dir: &str) -> ApiResult<Vec<(String, i64)>> {
    let depth = depth_of(dir);
    let key = path_key(dir);
    Ok(empty_dirs_in(conn, &key)?
        .into_iter()
        .filter(|(p, _)| path_key(p) != key)
        .map(|(p, created)| (name_of(prefix(&p, depth + 1)).to_owned(), created))
        .collect())
}

/// Properties cannot be set. Windows sets its own after every upload and
/// reports a failed copy unless told it worked, so those are accepted (and
/// dropped).
async fn proppatch(s: &Arc<Server>, access: Access, path: String, body: Body) -> ApiResult<Response> {
    let body = xml_body(body).await?;
    let props: Vec<Prop> = {
        let doc = parse_xml(&body)?;
        doc.descendants()
            .filter(|n| n.has_tag_name(("DAV:", "prop")))
            .flat_map(|n| n.children().filter(|c| c.is_element()))
            .map(prop_name)
            .collect()
    };
    let access2 = access.clone();
    let node = s.with_db(move |conn| find(conn, &access2, &path)).await?;
    let Some(node) = node else { return fail(StatusCode::NOT_FOUND, "not found") };
    let windows = props.iter().all(|(ns, _)| ns == "urn:schemas-microsoft-com:");
    let names: String = props.iter().map(empty_element).collect();
    Ok(xml_response(
        StatusCode::MULTI_STATUS,
        format!(
            "{XML}<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>{}</D:href><D:propstat><D:prop>{names}</D:prop>\
             <D:status>HTTP/1.1 {}</D:status></D:propstat></D:response></D:multistatus>\n",
            access.href(node.path(), matches!(node, Node::Dir { .. })),
            if windows { "200 OK" } else { "403 Forbidden" },
        ),
    ))
}

async fn lock(s: &Arc<Server>, access: Access, path: String, headers: &HeaderMap, body: Body) -> ApiResult<Response> {
    let timeout = text(headers, "timeout")
        .and_then(|t| t.split(',').find_map(|t| t.trim().strip_prefix("Second-")?.parse().ok()))
        .map_or(MAX_LOCK, |n| Duration::from_secs(n).clamp(Duration::from_secs(1), MAX_LOCK));
    let cond = Conditions::of(headers)?;
    let body = xml_body(body).await?;
    let lock_body = |l: &Lock| {
        format!("{XML}<D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{}</D:lockdiscovery></D:prop>\n", active_lock(&access, l))
    };

    if body.trim().is_empty() {
        // Refreshing a lock held already.
        let covering: Vec<String> = s.locks_on(&path).into_iter().map(|l| l.token).collect();
        let mut locks = s.locks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(l) = locks.values_mut().find(|l| covering.contains(&l.token) && cond.tokens.contains(&l.token)) else {
            return fail(StatusCode::PRECONDITION_FAILED, "no such lock");
        };
        l.timeout = timeout;
        l.expires = Instant::now() + timeout;
        return Ok(xml_response(StatusCode::OK, lock_body(l)));
    }

    let owner = {
        let doc = parse_xml(&body)?;
        let has = |name: &str| doc.descendants().any(|n| n.has_tag_name(("DAV:", name)));
        if !has("exclusive") || !has("write") {
            return fail(StatusCode::FORBIDDEN, "only exclusive write locks are supported");
        }
        doc.descendants()
            .find(|n| n.has_tag_name(("DAV:", "owner")))
            .map(|n| n.descendants().filter(|t| t.is_text()).filter_map(|t| t.text()).collect::<String>().trim().to_owned())
            .unwrap_or_default()
    };
    let deep = text(headers, "depth") != Some("0");
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| ApiError::Internal(anyhow::anyhow!("getting random bytes: {e}")))?;
    let h: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let token = format!("opaquelocktoken:{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]);

    let (s2, access2) = (s.clone(), access.clone());
    let (lock, version) = s
        .with_db(move |conn| {
            let tx = conn.transaction()?;
            let node = find(&tx, &access2, &path)?;
            // Locks are exclusive: holding one does not allow another.
            let path = match &node {
                Some(n) => n.path().to_owned(),
                None => access2.target(&tx, &path)?.0,
            };
            cond.check(&s2, &path, node.as_ref())?;
            if !s2.locks_on(&path).is_empty() {
                return fail(StatusCode::LOCKED, "locked already");
            }
            let mut version = None;
            match node {
                Some(Node::Dir { .. }) if deep => {
                    let key = path_key(&path);
                    let locks = s2.locks.lock().unwrap_or_else(|e| e.into_inner());
                    if locks.values().any(|l| inside(&path_key(&l.path), &key)) {
                        return fail(StatusCode::LOCKED, "something inside is locked");
                    }
                }
                Some(_) => {}
                // Locking a new name makes an empty file there.
                None => {
                    s2.check_locks(&path, Touch::Tree, &cond.tokens)?;
                    let empty = CommitReq {
                        path: path.clone(),
                        base_version: None,
                        size: 0,
                        mtime: now_ms(),
                        hash: blake3::hash(b"").to_hex().to_string(),
                        chunks: Vec::new(),
                    };
                    version = Some(commit_in(&tx, &empty, true)?);
                }
            }
            let lock = Lock { token, path, deep, owner, timeout, expires: Instant::now() + timeout };
            let mut locks = s2.locks.lock().unwrap_or_else(|e| e.into_inner());
            if locks.len() >= MAX_LOCKS {
                return fail(StatusCode::INSUFFICIENT_STORAGE, "too many locks");
            }
            tx.commit()?;
            locks.insert(lock.token.clone(), lock.clone());
            Ok((lock, version))
        })
        .await?;
    let code = match version {
        Some(v) => {
            s.publish(v);
            StatusCode::CREATED
        }
        None => StatusCode::OK,
    };
    let mut resp = xml_response(code, lock_body(&lock));
    if let Ok(v) = HeaderValue::from_str(&format!("<{}>", lock.token)) {
        resp.headers_mut().insert("lock-token", v);
    }
    Ok(resp)
}

async fn unlock(s: &Arc<Server>, path: String, headers: &HeaderMap) -> ApiResult<Response> {
    let Some(token) = text(headers, "lock-token").map(|t| t.trim_start_matches('<').trim_end_matches('>')) else {
        return Err(ApiError::BadRequest("no Lock-Token".into()));
    };
    if !s.locks_on(&path).iter().any(|l| l.token == token) {
        return fail(StatusCode::CONFLICT, "no such lock here");
    }
    s.locks.lock().unwrap_or_else(|e| e.into_inner()).remove(token);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_stay_inside_the_folder() {
        let a = Access { dir: "Notes/面试".into(), read_only: false };
        assert_eq!(a.resolve("/dav").as_deref(), Some("Notes/面试"));
        assert_eq!(a.resolve("/dav/").as_deref(), Some("Notes/面试"));
        assert_eq!(a.resolve("/dav/C%2B%2B/a%20b.md").as_deref(), Some("Notes/面试/C++/a b.md"));
        for bad in ["/dav/../x", "/dav/%2e%2e/x", "/dav/a%2Fb", "/dav/a//b", "/dav/%zz", "/dav/%", "/dav/%ff", "/dav/a%5Cb", "/davx"] {
            assert_eq!(a.resolve(bad), None, "{bad}");
        }
        assert_eq!(a.href("Notes/面试/C++/a b.md", false), "/dav/C%2B%2B/a%20b.md");
        assert_eq!(a.href("notes/面试", true), "/dav/");
    }

    #[test]
    fn prefixes() {
        assert_eq!((prefix("a/b/c", 0), prefix("a/b/c", 1), prefix("a/b/c", 2), prefix("a/b/c", 3)), ("", "a", "a/b", "a/b/c"));
        assert!(inside("a/b", "a") && inside("a", "") && !inside("ab", "a") && !inside("a", "a") && !inside("", ""));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-4", 10), Some(Some(0..5)));
        assert_eq!(parse_range("bytes=5-", 10), Some(Some(5..10)));
        assert_eq!(parse_range("bytes=-3", 10), Some(Some(7..10)));
        assert_eq!(parse_range("bytes=-30", 10), Some(Some(0..10)));
        assert_eq!(parse_range("bytes=8-99", 10), Some(Some(8..10)));
        assert_eq!(parse_range("bytes=10-", 10), Some(None));
        assert_eq!(parse_range("bytes=0-", 0), Some(None));
        assert_eq!(parse_range("bytes=0-1,3-4", 10), None);
        assert_eq!(parse_range("bytes=4-2", 10), None);
    }

    #[test]
    fn if_headers() {
        let h = parse_if("(<urn:a> [\"e\"]) (Not <urn:b>)").unwrap();
        assert_eq!(
            h.lists,
            [
                vec![(true, Cond::Token("urn:a".into())), (true, Cond::Etag("\"e\"".into()))],
                vec![(false, Cond::Token("urn:b".into()))]
            ]
        );
        assert!(!h.tagged);
        assert!(parse_if("<http://h/dav/x> (<urn:a>)").unwrap().tagged);
        for bad in ["", "(", "(<a)", "x", "<a>", "(é)"] {
            assert_eq!(parse_if(bad), None, "{bad}");
        }
    }
}
