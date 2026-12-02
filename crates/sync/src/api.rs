//! Blocking client of the tide server's HTTP API.

use std::time::Duration;

use anyhow::{Context, bail};
use tide_proto::*;
use ureq::Agent;
use ureq::http::Response;

/// Outcome of a commit or delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done(i64),
    /// The server's file moved on since our base version.
    Conflict,
}

#[derive(Clone)]
pub struct Api {
    agent: Agent,
    base: String,
    auth: String,
}

/// An error reaching the server (as opposed to the server refusing a request).
#[derive(Debug)]
pub struct Offline(pub String);

impl std::fmt::Display for Offline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server unreachable: {}", self.0)
    }
}

impl std::error::Error for Offline {}

const MAX_JSON: u64 = 256 * 1024 * 1024;

impl Api {
    pub fn new(server: &str, token: &str) -> Self {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(concat!("tide/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self {
            agent,
            base: server.trim_end_matches('/').to_owned(),
            auth: format!("Bearer {}", token.trim()),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn checked(&self, resp: Result<Response<ureq::Body>, ureq::Error>) -> anyhow::Result<Response<ureq::Body>> {
        let mut resp = resp.map_err(|e| Offline(e.to_string()))?;
        let status = resp.status();
        if status.is_success() || status.as_u16() == 409 {
            return Ok(resp);
        }
        let msg = resp
            .body_mut()
            .read_json::<ErrorResp>()
            .map(|e| e.error)
            .unwrap_or_else(|_| status.canonical_reason().unwrap_or("").to_owned());
        if status.as_u16() == 401 {
            bail!("the server refused the token");
        }
        if status.is_server_error() || status.as_u16() == 502 || status.as_u16() == 504 {
            return Err(Offline(format!("{status} {msg}")).into());
        }
        bail!("{status}: {msg}")
    }

    fn json<T: serde::de::DeserializeOwned>(mut resp: Response<ureq::Body>) -> anyhow::Result<T> {
        resp.body_mut()
            .with_config()
            .limit(MAX_JSON)
            .read_json()
            .map_err(|e| Offline(format!("reading the response: {e}")).into())
    }

    pub fn ping(&self) -> anyhow::Result<PingResp> {
        let resp = self.checked(self.agent.get(self.url("/api/ping")).header("Authorization", &self.auth).call())?;
        let ping: PingResp = Self::json(resp)?;
        if ping.protocol != PROTOCOL {
            bail!("the server speaks protocol {}, this client {}", ping.protocol, PROTOCOL);
        }
        Ok(ping)
    }

    /// Changes after `since`; with `wait` > 0 the server holds the request
    /// up to that many seconds until something changes.
    pub fn changes(&self, since: i64, wait: u64) -> anyhow::Result<ChangesResp> {
        let resp = self.checked(
            self.agent
                .get(self.url("/api/changes"))
                .header("Authorization", &self.auth)
                .query("since", since.to_string())
                .query("wait", wait.to_string())
                .config()
                .timeout_global(Some(Duration::from_secs(wait + 60)))
                .build()
                .call(),
        )?;
        Self::json(resp)
    }

    pub fn missing(&self, hashes: Vec<String>) -> anyhow::Result<Vec<String>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let resp = self.checked(
            self.agent
                .post(self.url("/api/chunks/missing"))
                .header("Authorization", &self.auth)
                .send_json(&MissingReq { hashes }),
        )?;
        Ok(Self::json::<MissingResp>(resp)?.missing)
    }

    pub fn put_chunk(&self, hash: &str, data: &[u8]) -> anyhow::Result<()> {
        self.checked(
            self.agent
                .put(self.url(&format!("/api/chunks/{hash}")))
                .header("Authorization", &self.auth)
                .header("Content-Type", "application/octet-stream")
                .send(data),
        )?;
        Ok(())
    }

    pub fn get_chunk(&self, hash: &str) -> anyhow::Result<Vec<u8>> {
        let mut resp = self.checked(
            self.agent
                .get(self.url(&format!("/api/chunks/{hash}")))
                .header("Authorization", &self.auth)
                .call(),
        )?;
        let data = resp
            .body_mut()
            .with_config()
            .limit(CHUNK_MAX as u64 + 1)
            .read_to_vec()
            .map_err(|e| Offline(format!("downloading chunk {hash}: {e}")))?;
        if blake3::hash(&data).to_hex().as_str() != hash {
            bail!("chunk {hash} came back corrupted");
        }
        Ok(data)
    }

    fn outcome(&self, resp: Response<ureq::Body>) -> anyhow::Result<Outcome> {
        if resp.status().as_u16() == 409 {
            return Ok(Outcome::Conflict);
        }
        Ok(Outcome::Done(Self::json::<CommitResp>(resp)?.version))
    }

    pub fn commit(&self, req: &CommitReq) -> anyhow::Result<Outcome> {
        let resp = self
            .checked(
                self.agent
                    .post(self.url("/api/commit"))
                    .header("Authorization", &self.auth)
                    .send_json(req),
            )
            .with_context(|| format!("committing {}", req.path))?;
        self.outcome(resp)
    }

    pub fn delete(&self, req: &DeleteReq) -> anyhow::Result<Outcome> {
        let resp = self
            .checked(
                self.agent
                    .post(self.url("/api/delete"))
                    .header("Authorization", &self.auth)
                    .send_json(req),
            )
            .with_context(|| format!("deleting {}", req.path))?;
        self.outcome(resp)
    }
}

/// A directory on the server (from the web UI's listing).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct ServerDir {
    pub name: String,
    /// Files in it, all levels down.
    pub files: u64,
    pub size: u64,
}

#[derive(serde::Deserialize)]
struct Listing {
    folders: Vec<ServerDir>,
}

impl Api {
    /// The directories directly inside `dir` ("" for the top).
    pub fn folders(&self, dir: &str) -> anyhow::Result<Vec<ServerDir>> {
        let resp = self.checked(
            self.agent
                .get(self.url("/api/list"))
                .header("Authorization", &self.auth)
                .query("dir", dir)
                .call(),
        )?;
        Ok(Self::json::<Listing>(resp)?.folders)
    }
}

/// Is this error (anywhere in its chain) a failure to reach the server?
pub fn is_offline(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.downcast_ref::<Offline>().is_some())
}
