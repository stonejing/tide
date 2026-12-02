//! The client's record of what it and the server last agreed on.
//!
//! For each file, `entries` holds the merge base: the server version the
//! local file matched when it was last synced, and the local size and mtime
//! it had then. A file whose size and mtime still match its base has not
//! changed locally; one that differs has.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use tide_proto::{ChunkRef, Entry};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub path: String,
    pub version: i64,
    pub hash: String,
    pub size: u64,
    /// The local file's mtime (Unix ms) when it matched `version`.
    pub lmtime: i64,
    pub chunks: Vec<ChunkRef>,
}

pub struct StateDb {
    conn: Connection,
}

impl StateDb {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS entries(
                key TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                version INTEGER NOT NULL,
                hash TEXT NOT NULL,
                size INTEGER NOT NULL,
                lmtime INTEGER NOT NULL,
                chunks TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS pending(key TEXT PRIMARY KEY, entry TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        Ok(Self { conn })
    }

    /// Ties this state to a server and folder; if either changed, the old
    /// bases mean nothing, so they are dropped and the next pass merges the
    /// folder and the server afresh (by content).
    pub fn bind(&mut self, server: &str, folder: &str) -> anyhow::Result<bool> {
        let identity = format!("{server}\n{folder}");
        let old = self.meta("identity")?;
        if old.as_deref() == Some(identity.as_str()) {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        tx.execute_batch("DELETE FROM entries; DELETE FROM pending; DELETE FROM meta;")?;
        tx.execute("INSERT INTO meta(k, v) VALUES ('identity', ?1)", [identity])?;
        tx.commit()?;
        Ok(old.is_some())
    }

    fn meta(&self, k: &str) -> rusqlite::Result<Option<String>> {
        self.conn.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional()
    }

    pub fn get_meta(&self, k: &str) -> anyhow::Result<Option<String>> {
        Ok(self.meta(k)?)
    }

    pub fn set_meta(&self, k: &str, v: &str) -> anyhow::Result<()> {
        self.conn.execute("INSERT INTO meta(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = ?2", [k, v])?;
        Ok(())
    }

    pub fn cursor(&self) -> anyhow::Result<i64> {
        Ok(self.meta("cursor")?.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    pub fn set_cursor(&self, cursor: i64) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(k, v) VALUES ('cursor', ?1) ON CONFLICT(k) DO UPDATE SET v = ?1",
            [cursor.to_string()],
        )?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> anyhow::Result<Option<Base>> {
        Ok(self
            .conn
            .prepare_cached("SELECT path, version, hash, size, lmtime, chunks FROM entries WHERE key = ?1")?
            .query_row([key], row_base)
            .optional()?)
    }

    pub fn all(&self) -> anyhow::Result<Vec<(String, Base)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, path, version, hash, size, lmtime, chunks FROM entries")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, row_base_at(r, 1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn count(&self) -> anyhow::Result<u64> {
        Ok(self.conn.query_row("SELECT count(*) FROM entries", [], |r| r.get::<_, i64>(0))? as u64)
    }

    pub fn put(&self, key: &str, base: &Base) -> anyhow::Result<()> {
        self.conn.prepare_cached(
            "INSERT INTO entries(key, path, version, hash, size, lmtime, chunks)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(key) DO UPDATE SET path = ?2, version = ?3, hash = ?4, size = ?5, lmtime = ?6, chunks = ?7",
        )?
        .execute(params![
            key,
            base.path,
            base.version,
            base.hash,
            base.size as i64,
            base.lmtime,
            serde_json::to_string(&base.chunks)?
        ])?;
        Ok(())
    }

    pub fn remove(&self, key: &str) -> anyhow::Result<()> {
        self.conn.execute("DELETE FROM entries WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Remote changes that could not be applied yet (a file in use, say).
    pub fn pending(&self) -> anyhow::Result<Vec<(String, Entry)>> {
        let mut stmt = self.conn.prepare("SELECT key, entry FROM pending")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (key, text) = row?;
            if let Ok(entry) = serde_json::from_str(&text) {
                out.push((key, entry));
            }
        }
        Ok(out)
    }

    pub fn put_pending(&self, key: &str, entry: &Entry) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO pending(key, entry) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET entry = ?2",
            params![key, serde_json::to_string(entry)?],
        )?;
        Ok(())
    }

    pub fn remove_pending(&self, key: &str) -> anyhow::Result<()> {
        self.conn.execute("DELETE FROM pending WHERE key = ?1", [key])?;
        Ok(())
    }
}

fn row_base(r: &rusqlite::Row) -> rusqlite::Result<Base> {
    row_base_at(r, 0)
}

fn row_base_at(r: &rusqlite::Row, i: usize) -> rusqlite::Result<Base> {
    let chunks: String = r.get(i + 5)?;
    Ok(Base {
        path: r.get(i)?,
        version: r.get(i + 1)?,
        hash: r.get(i + 2)?,
        size: r.get::<_, i64>(i + 3)? as u64,
        lmtime: r.get(i + 4)?,
        chunks: serde_json::from_str(&chunks).unwrap_or_default(),
    })
}
