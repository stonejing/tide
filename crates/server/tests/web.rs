//! The web page's file operations: new folders, uploads, edits, moves and
//! renames, deletions.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

const TOKEN: &str = "web-test-token-0123456789";

struct Server {
    addr: SocketAddr,
    _data: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

fn server() -> Server {
    let data = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let s = tide_server::Server::open(data.path(), TOKEN.into()).unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move { axum::serve(listener, tide_server::router(s)).await.unwrap() });
    Server { addr, _data: data, _rt: rt }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

impl Server {
    /// The status and body of a request with the token.
    fn call(&self, method: &str, path: &str, body: &[u8]) -> (u16, String) {
        let mut c = TcpStream::connect(self.addr).unwrap();
        let json = if body.first() == Some(&b'{') { "Content-Type: application/json\r\n" } else { "" };
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\n{json}Content-Length: {}\r\n\r\n",
            self.addr,
            body.len()
        );
        c.write_all(head.as_bytes()).unwrap();
        let _ = c.write_all(body);
        let mut all = Vec::new();
        let _ = c.read_to_end(&mut all);
        let text = String::from_utf8_lossy(&all).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().parse().unwrap(), body.to_owned())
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
