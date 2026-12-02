//! Wire types and path rules shared by the tide server and its clients.
//!
//! The model: the server keeps one row per file path. Every change (a new
//! version or a deletion) takes the next value of a global sequence, and that
//! value becomes the row's `version`. Clients follow the sequence through
//! `GET /api/changes?since=N` and commit with the version they last saw
//! (`base_version`), so a stale commit is refused with 409 instead of
//! overwriting someone else's change.
//!
//! File content is stored as content-defined chunks addressed by BLAKE3.

use serde::{Deserialize, Serialize};

/// Content-defined chunking bounds, in bytes. Shared so every client cuts the
/// same file into the same chunks (and the server can bound uploads).
pub const CHUNK_MIN: u32 = 256 * 1024;
pub const CHUNK_AVG: u32 = 1024 * 1024;
pub const CHUNK_MAX: u32 = 4 * 1024 * 1024;

/// API version clients check with `GET /api/ping`.
pub const PROTOCOL: u32 = 1;

/// One chunk of a file: its BLAKE3 hash (64 lowercase hex) and length.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    pub h: String,
    pub n: u32,
}

/// A file as the server knows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative path, `/`-separated.
    pub path: String,
    pub version: i64,
    pub deleted: bool,
    pub size: u64,
    /// Modification time, Unix milliseconds.
    pub mtime: i64,
    /// BLAKE3 of the whole content (empty when deleted).
    pub hash: String,
    pub chunks: Vec<ChunkRef>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PingResp {
    pub protocol: u32,
    pub server: String,
    pub seq: i64,
}

/// `GET /api/changes?since=N&limit=L&wait=S`: entries with `version > since`,
/// oldest first. `more` says a further page is waiting.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChangesResp {
    pub entries: Vec<Entry>,
    pub seq: i64,
    pub more: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MissingReq {
    pub hashes: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MissingResp {
    pub missing: Vec<String>,
}

/// `POST /api/commit`: make `path` the file made of `chunks`.
/// `base_version` is the version the client's copy derives from (`None` for a
/// file the client has never seen on the server).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CommitReq {
    pub path: String,
    pub base_version: Option<i64>,
    pub size: u64,
    pub mtime: i64,
    pub hash: String,
    pub chunks: Vec<ChunkRef>,
}

/// `POST /api/delete`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeleteReq {
    pub path: String,
    pub base_version: i64,
}

/// Success of a commit or delete.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CommitResp {
    pub version: i64,
}

/// Body of a 409: what the server has now.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConflictResp {
    pub current: Option<Entry>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ErrorResp {
    pub error: String,
}

/// Is `s` a BLAKE3 hash as tide writes it (64 lowercase hex digits)?
pub fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The key two paths collide on. Windows clients see `A.txt` and `a.txt` as
/// one file, so the server keeps at most one live path per key.
pub fn path_key(path: &str) -> String {
    path.to_lowercase()
}

/// Can `path` be synced to every client? Relative, `/`-separated, and a valid
/// Windows name in every component.
pub fn valid_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/').all(valid_component)
}

fn valid_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.len() > 255 {
        return false;
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return false;
    }
    if name
        .chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    !reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert!(valid_path("a/b c/d.txt"));
        assert!(valid_path("中文/文件.md"));
        assert!(!valid_path(""));
        assert!(!valid_path("/abs"));
        assert!(!valid_path("a//b"));
        assert!(!valid_path("a/../b"));
        assert!(!valid_path("a\\b"));
        assert!(!valid_path("what?.txt"));
        assert!(!valid_path("dir/CON.txt"));
        assert!(!valid_path("trailing."));
        assert!(valid_path("COM10.txt"));
        assert!(valid_path("console.log"));
    }

    #[test]
    fn hashes() {
        assert!(is_hash(&"a".repeat(64)));
        assert!(!is_hash(&"A".repeat(64)));
        assert!(!is_hash("abc"));
    }
}
