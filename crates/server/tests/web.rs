//! The web page's file operations: new folders, uploads, edits, moves and
//! renames, deletions.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

const TOKEN: &str = "web-test-token-0123456789";

struct Server {
    addr: SocketAddr,
    data: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

fn server() -> Server {
    let data = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let s = tide_server::Server::open(data.path(), TOKEN.into()).unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move { axum::serve(listener, tide_server::router(s)).await.unwrap() });
    Server { addr, data, _rt: rt }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

impl Server {
    /// Sends a request with optional auth and extra headers, returning (status, headers, decoded_body).
    fn raw(&self, method: &str, path: &str, auth: bool, extra_headers: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        let mut c = TcpStream::connect(self.addr).unwrap();
        let auth_hdr = if auth { format!("Authorization: Bearer {TOKEN}\r\n") } else { String::new() };
        let json = if body.first() == Some(&b'{') { "Content-Type: application/json\r\n" } else { "" };
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n{auth_hdr}{json}{extra_headers}Content-Length: {}\r\n\r\n",
            self.addr,
            body.len()
        );
        c.write_all(head.as_bytes()).unwrap();
        let _ = c.write_all(body);
        let mut all = Vec::new();
        let _ = c.read_to_end(&mut all);
        let sep = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head_str = String::from_utf8_lossy(&all[..sep]).into_owned();
        let code: u16 = head_str.split(' ').nth(1).unwrap().parse().unwrap();
        let mut body_bytes = all[sep + 4..].to_vec();
        if head_str.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            body_bytes = unchunk(&body_bytes);
        }
        (code, head_str, body_bytes)
    }

    /// The status and body of a request with the token.
    fn call(&self, method: &str, path: &str, body: &[u8]) -> (u16, String) {
        let (code, _, bytes) = self.raw(method, path, true, "", body);
        (code, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn post(&self, path: &str, json: &str) -> (u16, String) {
        self.call("POST", path, json.as_bytes())
    }

    fn upload(&self, path: &str, extra: &str, body: &[u8]) -> (u16, String) {
        self.call("PUT", &format!("/api/upload?path={}{extra}", enc(path)), body)
    }

    fn get(&self, path: &str) -> String {
        let (code, body) = self.call("GET", &format!("/api/file?path={}", enc(path)), b"");
        assert_eq!(code, 200, "{path}: {body}");
        body
    }

    /// The folder names and file names in `dir`.
    fn ls(&self, dir: &str) -> (Vec<String>, Vec<String>) {
        let (code, body) = self.call("GET", &format!("/api/list?dir={}", enc(dir)), b"");
        assert_eq!(code, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let names = |k: &str| v[k].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_owned()).collect();
        (names("folders"), names("files"))
    }
}

fn version(body: &str) -> i64 {
    serde_json::from_str::<serde_json::Value>(body).unwrap()["version"].as_i64().unwrap()
}

#[test]
fn folders_and_files() {
    let s = server();

    // New folders, empty until a file lands in them.
    assert_eq!(s.post("/api/mkdir", r#"{"path":"笔记"}"#).0, 200);
    assert_eq!(s.post("/api/mkdir", r#"{"path":"笔记/草稿"}"#).0, 200);
    assert_eq!(s.ls(""), (vec!["笔记".to_owned()], vec![]));
    assert_eq!(s.ls("笔记"), (vec!["草稿".to_owned()], vec![]));
    let (code, body) = s.post("/api/mkdir", r#"{"path":"笔记"}"#);
    assert_eq!(code, 409, "{body}");
    assert!(body.contains("同名"), "{body}");
    assert_eq!(s.post("/api/mkdir", r#"{"path":"没有/这个"}"#).0, 409, "the parent must exist");
    assert_eq!(s.post("/api/mkdir", r#"{"path":"a?b"}"#).0, 400);
    assert_eq!(s.post("/api/mkdir", r#"{"path":"/"}"#).0, 400);

    // A new file, then an edit of it.
    let (code, body) = s.upload("笔记/草稿/a.md", "", b"one");
    assert_eq!(code, 200, "{body}");
    let v1 = version(&body);
    let (code, body) = s.upload("笔记/草稿/a.md", &format!("&base={v1}"), b"two");
    assert_eq!(code, 200, "{body}");
    assert_eq!(s.get("笔记/草稿/a.md"), "two");
    // An edit of the old version would lose "two".
    assert_eq!(s.upload("笔记/草稿/a.md", &format!("&base={v1}"), b"three").0, 409);
    assert_eq!(s.get("笔记/草稿/a.md"), "two");
    // `base=0`: only a new file, also where one was deleted.
    assert_eq!(s.upload("笔记/草稿/a.md", "&base=0", b"x").0, 409);
    assert_eq!(s.get("笔记/草稿/a.md"), "two");
    s.upload("gone.txt", "", b"1");
    s.post("/api/remove", r#"{"path":"gone.txt"}"#);
    assert_eq!(s.upload("gone.txt", "&base=0", b"2").0, 200);
    assert_eq!(s.get("gone.txt"), "2");
    s.post("/api/remove", r#"{"path":"gone.txt"}"#);
    // A file cannot take a folder's name.
    assert_eq!(s.upload("笔记/草稿", "", b"x").0, 409);

    // Renames, a file and a folder.
    assert_eq!(s.post("/api/move", r#"{"from":"笔记/草稿/a.md","to":"笔记/草稿/b.md"}"#).0, 200);
    assert_eq!(s.ls("笔记/草稿"), (vec![], vec!["b.md".to_owned()]));
    assert_eq!(s.post("/api/move", r#"{"from":"笔记/草稿","to":"笔记/定稿"}"#).0, 200);
    assert_eq!(s.ls("笔记"), (vec!["定稿".to_owned()], vec![]));
    assert_eq!(s.get("笔记/定稿/b.md"), "two");
    // Only the case.
    assert_eq!(s.post("/api/move", r#"{"from":"笔记/定稿/b.md","to":"笔记/定稿/B.md"}"#).0, 200);
    assert_eq!(s.ls("笔记/定稿"), (vec![], vec!["B.md".to_owned()]));

    // Moves to another folder; nothing is replaced.
    s.upload("c.txt", "", b"c");
    assert_eq!(s.post("/api/move", r#"{"from":"c.txt","to":"笔记/c.txt"}"#).0, 200);
    s.upload("c.txt", "", b"another");
    let (code, body) = s.post("/api/move", r#"{"from":"c.txt","to":"笔记/c.txt"}"#);
    assert_eq!(code, 409, "{body}");
    assert_eq!(s.get("笔记/c.txt"), "c");
    assert_eq!(s.post("/api/move", r#"{"from":"笔记","to":"笔记/定稿/笔记"}"#).0, 403);
    assert_eq!(s.post("/api/move", r#"{"from":"none","to":"x"}"#).0, 404);
    assert_eq!(s.post("/api/move", r#"{"from":"c.txt","to":"没有/c.txt"}"#).0, 409);
    assert_eq!(s.post("/api/move", r#"{"from":"","to":"x"}"#).0, 400);

    // The sync clients see the move as a deletion and a new file.
    let (_, changes) = s.call("GET", "/api/changes?since=0", b"");
    assert!(changes.contains(r#""path":"笔记/定稿/B.md""#), "{changes}");

    // The trash has what was deleted, not the old places of what was moved.
    let (_, trash) = s.call("GET", "/api/trash", b"");
    assert!(trash.contains("gone.txt") && !trash.contains("草稿") && !trash.contains(r#""path":"c.txt""#), "{trash}");

    // Deletions: the folder that held the file stays.
    let (code, body) = s.post("/api/remove", r#"{"path":"笔记/定稿/B.md"}"#);
    assert_eq!((code, body.as_str()), (200, r#"{"removed":1}"#));
    assert_eq!(s.ls("笔记/定稿"), (vec![], vec![]));
    assert_eq!(s.ls("笔记").0, vec!["定稿".to_owned()]);
    // A folder with everything in it.
    let (code, body) = s.post("/api/remove", r#"{"path":"笔记","dir":true}"#);
    assert_eq!((code, body.as_str()), (200, r#"{"removed":1}"#));
    assert_eq!(s.ls(""), (vec![], vec!["c.txt".to_owned()]));
    // The trash keeps the files.
    let (_, trash) = s.call("GET", "/api/trash", b"");
    assert!(trash.contains("笔记/c.txt") && trash.contains("笔记/定稿/B.md"), "{trash}");
    assert_eq!(s.post("/api/remove", r#"{"path":"","dir":true}"#).0, 400);
}

fn unchunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let len_str = std::str::from_utf8(&data[..pos]).unwrap().trim();
        let len = usize::from_str_radix(len_str, 16).unwrap();
        data = &data[pos + 2..];
        if len == 0 {
            break;
        }
        out.extend_from_slice(&data[..len]);
        data = &data[len + 2..];
    }
    out
}

#[test]
fn search_chunked_upload_zip_and_manage() {
    let s = server();
    s.upload("Projects/Rust/main.rs", "", b"fn main() {}");
    s.upload("Projects/Notes/readme.md", "", b"# Hello");
    s.upload("Photos/2026/trip.jpg", "", b"jpeg-bytes");
    s.post("/api/mkdir", r#"{"path":"Projects/EmptyRust"}"#);

    // Global search across nested folders (case-insensitive).
    let (code, body) = s.call("GET", "/api/search?q=rust", b"");
    assert_eq!(code, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let files: Vec<&str> = v["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    let folders: Vec<&str> = v["folders"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(files, vec!["Projects/Rust/main.rs"]);
    assert!(folders.contains(&"Projects/Rust") && folders.contains(&"Projects/EmptyRust"), "{folders:?}");

    // Chunked upload across multiple parts (including retry of a part).
    let payload: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
    let (code, body) = s.post("/api/upload/init", &format!(r#"{{"path":"big/chunked.bin","size":{}}}"#, payload.len()));
    assert_eq!(code, 200, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_owned();
    let (code, _) = s.call("PUT", &format!("/api/upload/part?id={id}&offset=0"), &payload[..40_000]);
    assert_eq!(code, 200);
    // Retrying part 0 is idempotent.
    let (code, _) = s.call("PUT", &format!("/api/upload/part?id={id}&offset=0"), &payload[..40_000]);
    assert_eq!(code, 200);
    let (code, _) = s.call("PUT", &format!("/api/upload/part?id={id}&offset=40000"), &payload[40_000..]);
    assert_eq!(code, 200);
    let (code, body) = s.post("/api/upload/finish", &format!(r#"{{"id":"{id}"}}"#));
    assert_eq!(code, 200, "{body}");
    let (code, _, downloaded) = s.raw("GET", "/api/file?path=big%2Fchunked.bin", true, "", b"");
    assert_eq!(code, 200);
    assert_eq!(downloaded, payload);

    // Streaming ZIP download (single folder + batch).
    let (code, hdrs, zip_bytes) = s.raw("GET", "/api/zip?dir=Projects", true, "", b"");
    assert_eq!(code, 200, "{hdrs}");
    assert!(zip_bytes.starts_with(b"PK\x03\x04"), "valid local header");
    assert!(zip_bytes.windows(4).any(|w| w == b"PK\x07\x08"), "has data descriptor");
    assert!(zip_bytes.windows(4).any(|w| w == b"PK\x01\x02"), "has central directory");
    assert!(zip_bytes.windows(4).any(|w| w == b"PK\x05\x06"), "has EOCD");
    assert!(zip_bytes.windows(12).any(|w| w == b"fn main() {}"), "contains file payload");

    let (code, _, batch_zip) = s.raw(
        "POST",
        "/api/zip",
        true,
        "",
        br#"{"items":[{"path":"Projects/Rust/main.rs","dir":false},{"path":"Photos","dir":true}]}"#,
    );
    assert_eq!(code, 200);
    assert!(batch_zip.windows(10).any(|w| w == b"jpeg-bytes"));
    assert!(batch_zip.windows(12).any(|w| w == b"fn main() {}"));

    // Trash purge + manual GC.
    s.post("/api/remove", r#"{"path":"Photos/2026/trip.jpg"}"#);
    let (_, trash_before) = s.call("GET", "/api/trash", b"");
    assert!(trash_before.contains("trip.jpg"));
    assert_eq!(s.post("/api/trash/purge", r#"{"path":"Photos/2026/trip.jpg"}"#).0, 200);
    let (_, trash_after) = s.call("GET", "/api/trash", b"");
    assert!(!trash_after.contains("trip.jpg"), "{trash_after}");
    assert_eq!(s.post("/api/gc", r#"{}"#).0, 200);

    // WebDAV password management via Web API.
    let (code, body) = s.post("/api/dav/passwords", r#"{"name":"obsidian","dir":"Projects/Notes","read_only":true}"#);
    assert_eq!(code, 200, "{body}");
    let pw = serde_json::from_str::<serde_json::Value>(&body).unwrap()["password"].as_str().unwrap().to_owned();
    assert_eq!(pw.len(), 24);
    let (code, body) = s.call("GET", "/api/dav/passwords", b"");
    assert_eq!(code, 200);
    assert!(body.contains("obsidian") && body.contains("Projects/Notes"));
    assert_eq!(s.post("/api/dav/passwords/remove", r#"{"name":"obsidian"}"#).0, 204);

    // Data portability: export, verify, online hot backup.
    let export_dir = tempfile::tempdir().unwrap();
    let (n_files, n_bytes) = tide_server::export_files(s.data.path(), export_dir.path()).unwrap();
    assert_eq!(n_files, 3);
    assert!(n_bytes > 100_000);
    assert_eq!(std::fs::read(export_dir.path().join("Projects/Rust/main.rs")).unwrap(), b"fn main() {}");
    assert_eq!(std::fs::read(export_dir.path().join("big/chunked.bin")).unwrap(), payload);

    let report = tide_server::verify_store(s.data.path()).unwrap();
    assert_eq!(report.files_checked, 3);
    assert!(report.chunks_checked >= 3);
    assert!(report.missing_chunks.is_empty() && report.corrupt_chunks.is_empty());

    let backup_dir = tempfile::tempdir().unwrap();
    let backup_file = backup_dir.path().join("backup.db");
    tide_server::backup_db(s.data.path(), &backup_file).unwrap();
    assert!(backup_file.metadata().unwrap().len() > 0);
}

#[test]
fn public_share_links_and_passwords() {
    let s = server();
    s.upload("Docs/secret.txt", "", b"top secret");
    s.upload("Album/a.txt", "", b"alpha");
    s.upload("Album/sub/b.txt", "", b"beta");
    s.upload("Private/no.txt", "", b"never shared");

    // 1. Password-protected single file share.
    let (code, body) = s.post("/api/shares", r#"{"path":"Docs/secret.txt","is_dir":false,"password":"2026","expires_in_secs":3600}"#);
    assert_eq!(code, 200, "{body}");
    let fid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_owned();

    // Public info hides contents when locked, and file download returns 401.
    let (code, _, bytes) = s.raw("GET", &format!("/s/{fid}/info"), false, "", b"");
    assert_eq!(code, 200);
    let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(info["locked"], true);
    assert_eq!(s.raw("GET", &format!("/s/{fid}/file"), false, "", b"").0, 401);

    // Wrong password fails; right password sets cookie and unlocks.
    assert_eq!(s.raw("POST", &format!("/s/{fid}/unlock"), false, "", br#"{"password":"wrong"}"#).0, 401);
    let (code, hdrs, _) = s.raw("POST", &format!("/s/{fid}/unlock"), false, "", br#"{"password":"2026"}"#);
    assert_eq!(code, 204, "{hdrs}");
    let cookie = hdrs
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("set-cookie").then(|| v.trim().split(';').next().unwrap().to_owned())
        })
        .unwrap();
    let cookie_hdr = format!("Cookie: {cookie}\r\n");
    let (code, _, file_bytes) = s.raw("GET", &format!("/s/{fid}/file"), false, &cookie_hdr, b"");
    assert_eq!(code, 200);
    assert_eq!(file_bytes, b"top secret");

    // 2. Public folder share + traversal prevention + ZIP download.
    let (code, body) = s.post("/api/shares", r#"{"path":"Album","is_dir":true}"#);
    assert_eq!(code, 200, "{body}");
    let did = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_owned();

    let (code, _, bytes) = s.raw("GET", &format!("/s/{did}/list"), false, "", b"");
    assert_eq!(code, 200);
    let list = String::from_utf8(bytes).unwrap();
    assert!(list.contains("a.txt") && list.contains("sub") && !list.contains("Private"));

    // Traversal outside shared folder is refused.
    assert_eq!(s.raw("GET", &format!("/s/{did}/file?path=..%2FPrivate%2Fno.txt"), false, "", b"").0, 400);

    // Download file and ZIP inside folder share.
    let (code, _, b_bytes) = s.raw("GET", &format!("/s/{did}/file?path=sub%2Fb.txt"), false, "", b"");
    assert_eq!(code, 200);
    assert_eq!(b_bytes, b"beta");
    let (code, _, zip_bytes) = s.raw("GET", &format!("/s/{did}/zip"), false, "", b"");
    assert_eq!(code, 200);
    assert!(zip_bytes.starts_with(b"PK\x03\x04"));
    assert!(zip_bytes.windows(5).any(|w| w == b"alpha") && zip_bytes.windows(4).any(|w| w == b"beta"));

    // Revoking share blocks further access.
    assert_eq!(s.post("/api/shares/delete", &format!(r#"{{"id":"{did}"}}"#)).0, 204);
    assert_eq!(s.raw("GET", &format!("/s/{did}/info"), false, "", b"").0, 404);
}
