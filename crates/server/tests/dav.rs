//! WebDAV over real HTTP against a server on a free port.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

use base64::Engine;
use tide_server::dav::Passwords;

const TOKEN: &str = "test-token-0123456789";

struct Server {
    addr: SocketAddr,
    data: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

struct Reply {
    code: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| l.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v))
    }

    fn hrefs(&self) -> Vec<String> {
        self.text().split("<D:response><D:href>").skip(1).map(|p| p.split('<').next().unwrap().to_owned()).collect()
    }
}

/// One app's login.
struct App<'a> {
    server: &'a Server,
    auth: String,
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

impl Server {
    fn app(&self, name: &str, dir: &str, read_only: bool) -> App<'_> {
        let password = Passwords::open(self.data.path()).unwrap().add(name, dir, read_only).unwrap();
        App { server: self, auth: basic(name, &password) }
    }

    fn raw(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut c = TcpStream::connect(self.addr).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n", self.addr, body.len());
        for (n, v) in headers {
            req += &format!("{n}: {v}\r\n");
        }
        req += "\r\n";
        c.write_all(req.as_bytes()).unwrap();
        // The server may answer (and hang up) before taking the body.
        let _ = c.write_all(body);
        let mut all = Vec::new();
        let _ = c.read_to_end(&mut all);
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").expect("no response");
        let head = String::from_utf8(all[..end].to_vec()).unwrap();
        let mut body = all[end + 4..].to_vec();
        if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            body = dechunk(&body);
        }
        Reply { code: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body }
    }

    fn changes(&self) -> String {
        self.raw("GET", "/api/changes?since=0", &[("Authorization", &format!("Bearer {TOKEN}"))], b"").text()
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(std::str::from_utf8(&b[..i]).unwrap(), 16).unwrap();
        if n == 0 {
            break;
        }
        out.extend(&b[i + 2..i + 2 + n]);
        b = &b[i + 4 + n..];
    }
    out
}

fn basic(name: &str, password: &str) -> String {
    format!("Basic {}", base64::prelude::BASE64_STANDARD.encode(format!("{name}:{password}")))
}

impl App<'_> {
    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut all = vec![("Authorization", self.auth.as_str())];
        all.extend(headers);
        self.server.raw(method, path, &all, body)
    }

    fn code(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
        self.send(method, path, headers, b"").code
    }

    fn put(&self, path: &str, body: &[u8]) -> u16 {
        self.send("PUT", path, &[], body).code
    }

    fn get(&self, path: &str) -> Vec<u8> {
        let r = self.send("GET", path, &[], b"");
        assert_eq!(r.code, 200, "GET {path}");
        r.body
    }

    fn ls(&self, path: &str, depth: &str) -> Vec<String> {
        let r = self.send("PROPFIND", path, &[("Depth", depth)], b"");
        assert_eq!(r.code, 207, "PROPFIND {path}: {}", r.text());
        r.hrefs()
    }
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 2654435761u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
fn passwords() {
    let s = server();
    let r = s.raw("PROPFIND", "/dav/", &[], b"");
    assert_eq!(r.code, 401);
    assert!(r.header("www-authenticate").unwrap().starts_with("Basic "));
    // Neither the main token nor a wrong password will do.
    assert_eq!(s.raw("GET", "/dav/x", &[("Authorization", &format!("Bearer {TOKEN}"))], b"").code, 401);
    assert_eq!(s.raw("GET", "/dav/x", &[("Authorization", &basic("viva", TOKEN))], b"").code, 401);

    let app = s.app("viva", "", false);
    assert_eq!(app.put("/dav/a.txt", b"a"), 201);
    assert_eq!(s.raw("GET", "/dav/a.txt", &[("Authorization", &basic("viva", "wrong"))], b"").code, 401);
    // An app password opens nothing else.
    assert_eq!(app.send("GET", "/api/list", &[], b"").code, 401);

    let all = Passwords::open(s.data.path()).unwrap();
    assert!(all.add("viva", "", false).is_err(), "a name is used once");
    assert!(all.add("a:b", "", false).is_err());
    assert!(all.add("x", "../up", false).is_err());
    assert!(all.remove("viva").unwrap());
    assert_eq!(app.code("GET", "/dav/a.txt", &[]), 401, "revoked at once");
}

#[test]
fn limited_to_a_folder_and_to_reading() {
    let s = server();
    let all = s.app("all", "", false);
    assert_eq!(all.code("MKCOL", "/dav/Notes", &[]), 201);
    assert_eq!(all.code("MKCOL", "/dav/Notes/prep", &[]), 201);
    assert_eq!(all.put("/dav/Notes/prep/q.md", b"question"), 201);
    assert_eq!(all.put("/dav/Notes/private.md", b"secret"), 201);

    let viva = s.app("viva", "Notes/prep", true);
    assert_eq!(viva.ls("/dav/", "infinity"), ["/dav/", "/dav/q.md"]);
    assert_eq!(viva.get("/dav/q.md"), b"question");
    for path in ["/dav/../private.md", "/dav/%2e%2e/private.md", "/dav/..%2fprivate.md", "/dav/private.md", "/dav/Notes/private.md"] {
        assert_eq!(viva.code("GET", path, &[]), 404, "{path}");
    }
    for method in ["PUT", "DELETE", "MKCOL", "LOCK", "PROPPATCH", "MOVE", "COPY"] {
        assert_eq!(viva.code(method, "/dav/q.md", &[("Destination", "/dav/z.md")]), 403, "{method}");
    }
    assert_eq!(all.get("/dav/Notes/prep/q.md"), b"question");

    // Writes of a limited password stay inside, too.
    let writer = s.app("writer", "Notes/prep", false);
    assert_eq!(writer.code("COPY", "/dav/q.md", &[("Destination", "/dav/../out.md")]), 400);
    assert_eq!(writer.code("COPY", "/dav/q.md", &[("Destination", "/api/out.md")]), 502);
    assert_eq!(writer.code("DELETE", "/dav/", &[]), 403);
    assert_eq!(writer.put("/dav/new.md", b"n"), 201);
    assert_eq!(all.get("/dav/Notes/prep/new.md"), b"n");
    // A folder that does not exist yet is simply empty.
    assert_eq!(s.app("fresh", "Not/yet", false).ls("/dav/", "1"), ["/dav/"]);
}

#[test]
fn files_round_trip() {
    let s = server();
    let app = s.app("app", "", false);
    let big = noise(6_000_000);
    assert_eq!(app.put("/dav/big.bin", &big), 201);
    assert_eq!(app.get("/dav/big.bin"), big);
    assert_eq!(app.put("/dav/empty", b""), 201);
    assert_eq!(app.get("/dav/empty"), b"");
    assert_eq!(app.put("/dav/%E9%9D%A2%E8%AF%95%20%26%20C%2B%2B.md", "内容".as_bytes()), 201);
    assert_eq!(app.ls("/dav/", "1"), ["/dav/", "/dav/big.bin", "/dav/empty", "/dav/%E9%9D%A2%E8%AF%95%20%26%20C%2B%2B.md"]);

    // Ranges, over chunk boundaries.
    let r = app.send("GET", "/dav/big.bin", &[("Range", "bytes=100-5500099")], b"");
    assert_eq!((r.code, r.header("content-range")), (206, Some("bytes 100-5500099/6000000")));
    assert!(r.body == big[100..5_500_100]);
    let r = app.send("GET", "/dav/big.bin", &[("Range", "bytes=-7")], b"");
    assert!(r.body == big[5_999_993..]);
    assert_eq!(app.code("GET", "/dav/big.bin", &[("Range", "bytes=6000000-")]), 416);
    let r = app.send("HEAD", "/dav/big.bin", &[], b"");
    assert_eq!((r.code, r.header("content-length"), r.body.len()), (200, Some("6000000"), 0));

    // Conditional requests.
    let tag = r.header("etag").unwrap().to_owned();
    assert_eq!(app.code("GET", "/dav/big.bin", &[("If-None-Match", &tag)]), 304);
    assert_eq!(app.code("PUT", "/dav/big.bin", &[("If-None-Match", "*")]), 412);
    assert_eq!(app.code("PUT", "/dav/big.bin", &[("If-Match", "\"other\"")]), 412);
    assert_eq!(app.code("PUT", "/dav/none", &[("If-Match", "*")]), 412);
    assert_eq!(app.code("PUT", "/dav/big.bin", &[("If", "([\"other\"])")]), 412);
    assert_eq!(app.get("/dav/big.bin").len(), big.len());
    let r = app.send("PUT", "/dav/big.bin", &[("If-Match", &tag), ("X-OC-Mtime", "1700000000")], b"v2");
    assert_eq!((r.code, r.header("x-oc-mtime")), (204, Some("accepted")));
    let h = app.send("HEAD", "/dav/big.bin", &[], b"");
    assert_eq!(h.header("last-modified"), Some("Tue, 14 Nov 2023 22:13:20 GMT"));
    assert_eq!(h.header("etag"), r.header("etag"));

    // An upload cut short changes nothing.
    let mut c = TcpStream::connect(s.addr).unwrap();
    write!(c, "PUT /dav/big.bin HTTP/1.1\r\nHost: x\r\nAuthorization: {}\r\nContent-Length: 1000\r\n\r\nhalf", app.auth).unwrap();
    c.shutdown(std::net::Shutdown::Write).unwrap();
    let _ = c.read_to_end(&mut Vec::new());
    assert_eq!(app.get("/dav/big.bin"), b"v2");

    assert_eq!(app.put("/dav/nowhere/x.txt", b"x"), 409);
    assert_eq!(app.put("/dav/empty/x.txt", b"x"), 409, "a file is not a folder");
    assert_eq!(app.put("/dav/what%3F.txt", b"x"), 400);
    assert_eq!(app.code("PUT", "/dav/big.bin", &[("Content-Range", "bytes 0-1/5")]), 400);
}

#[test]
fn folders() {
    let s = server();
    let app = s.app("app", "", false);
    assert_eq!(app.code("MKCOL", "/dav/a/b", &[]), 409);
    assert_eq!(app.code("MKCOL", "/dav/a", &[]), 201);
    assert_eq!(app.code("MKCOL", "/dav/a/", &[]), 405);
    assert_eq!(app.code("MKCOL", "/dav/a/b", &[]), 201);
    assert_eq!(app.ls("/dav/", "infinity"), ["/dav/", "/dav/a/", "/dav/a/b/"]);
    assert_eq!(app.put("/dav/a", b"x"), 405);

    // A folder outlives the last file deleted through WebDAV.
    assert_eq!(app.put("/dav/a/b/f.txt", b"1"), 201);
    assert_eq!(app.ls("/dav/a/b", "1"), ["/dav/a/b/", "/dav/a/b/f.txt"]);
    assert_eq!(app.code("DELETE", "/dav/a/b/f.txt", &[]), 204);
    assert_eq!(app.ls("/dav/a", "infinity"), ["/dav/a/", "/dav/a/b/"]);

    // Names differing only in case are one file, spelled as first written.
    assert_eq!(app.put("/dav/A/B/G.txt", b"1"), 201);
    assert_eq!(app.put("/dav/a/b/g.TXT", b"2"), 204);
    assert_eq!(app.ls("/dav/a/b", "1"), ["/dav/a/b/", "/dav/a/b/G.txt"]);
    assert_eq!(app.get("/dav/a/b/g.txt"), b"2");

    // "a-b" sorts between "a" and "a/": not inside "a".
    assert_eq!(app.put("/dav/a-b", b"x"), 201);
    assert_eq!(app.put("/dav/a0", b"x"), 201);
    assert_eq!(app.code("DELETE", "/dav/a", &[]), 204);
    assert_eq!(app.ls("/dav/", "infinity"), ["/dav/", "/dav/a-b", "/dav/a0"]);
    assert_eq!(app.code("DELETE", "/dav/a", &[]), 404);

    // The sync clients see the deletion; the trash keeps the file.
    assert!(s.changes().contains(r#""path":"a/b/G.txt","version""#), "{}", s.changes());
    let trash = s.raw("GET", "/api/trash", &[("Authorization", &format!("Bearer {TOKEN}"))], b"").text();
    assert!(trash.contains("a/b/G.txt"), "{trash}");
}

#[test]
fn copies_and_moves() {
    let s = server();
    let app = s.app("app", "", false);
    let to = |m: &str, from: &str, dest: &str, overwrite: &str| app.code(m, from, &[("Destination", dest), ("Overwrite", overwrite)]);
    app.code("MKCOL", "/dav/d", &[]);
    app.code("MKCOL", "/dav/d/empty", &[]);
    app.put("/dav/d/one.txt", b"1");
    app.put("/dav/two.txt", b"2");

    let full = format!("https://{}/dav/d2", s.addr); // TLS ended at a proxy
    assert_eq!(to("COPY", "/dav/d/", &full, "T"), 201);
    assert_eq!(app.ls("/dav/d2", "infinity"), ["/dav/d2/", "/dav/d2/empty/", "/dav/d2/one.txt"]);
    assert_eq!(to("COPY", "/dav/d", "http://elsewhere/dav/d2", "T"), 502);
    assert_eq!(to("COPY", "/dav/d", "/dav/d2", "F"), 412);
    assert_eq!(to("COPY", "/dav/d", "/dav/d/in", "T"), 403);
    assert_eq!(to("MOVE", "/dav/d/one.txt", "/dav/d", "T"), 403);
    assert_eq!(to("COPY", "/dav/d", "/dav/d", "T"), 403);
    assert_eq!(to("MOVE", "/dav/two.txt", "/dav/no/two.txt", "T"), 409);
    assert_eq!(to("MOVE", "/dav/none", "/dav/x", "T"), 404);

    assert_eq!(to("MOVE", "/dav/two.txt", "/dav/d/one.txt", "T"), 204);
    assert_eq!(app.get("/dav/d/one.txt"), b"2");
    assert_eq!(app.code("GET", "/dav/two.txt", &[]), 404);
    assert_eq!(to("MOVE", "/dav/d", "/dav/moved", "T"), 201);
    assert_eq!(app.ls("/dav/", "infinity"), [
        "/dav/", "/dav/d2/", "/dav/d2/empty/", "/dav/d2/one.txt", "/dav/moved/", "/dav/moved/empty/", "/dav/moved/one.txt"
    ]);

    // Renames that change the case only.
    assert_eq!(to("MOVE", "/dav/moved/one.txt", "/dav/moved/One.txt", "F"), 201);
    assert_eq!(to("MOVE", "/dav/moved", "/dav/Moved", "F"), 201);
    assert_eq!(app.ls("/dav/moved", "infinity"), ["/dav/Moved/", "/dav/Moved/empty/", "/dav/Moved/One.txt"]);
    assert_eq!(app.get("/dav/Moved/One.txt"), b"2");

    // A folder replaced by a file.
    app.put("/dav/f", b"f");
    assert_eq!(to("MOVE", "/dav/f", "/dav/d2", "T"), 204);
    assert_eq!(app.get("/dav/d2"), b"f");
    assert_eq!(app.ls("/dav/", "1"), ["/dav/", "/dav/d2", "/dav/Moved/"]);
}

const LOCK: &[u8] = br#"<?xml version="1.0"?><d:lockinfo xmlns:d="DAV:"><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:owner><d:href>me &amp; co</d:href></d:owner></d:lockinfo>"#;

#[test]
fn locks() {
    let s = server();
    let app = s.app("app", "", false);
    app.code("MKCOL", "/dav/d", &[]);
    app.put("/dav/d/f", b"1");

    let r = app.send("LOCK", "/dav/d/f", &[("Timeout", "Second-60")], LOCK);
    assert_eq!(r.code, 200);
    assert!(r.text().contains("me &amp; co") && r.text().contains("Second-60"), "{}", r.text());
    let token = r.header("lock-token").unwrap().to_owned();
    let cond = format!("({token})");
    assert_eq!(app.put("/dav/d/f", b"2"), 423);
    assert_eq!(app.code("DELETE", "/dav/d", &[]), 423, "it has something locked inside");
    assert_eq!(app.code("MOVE", "/dav/d/f", &[("Destination", "/dav/g")]), 423);
    assert_eq!(app.send("LOCK", "/dav/d/f", &[], LOCK).code, 423);
    assert_eq!(app.send("LOCK", "/dav/d", &[], LOCK).code, 423);
    assert_eq!(app.send("PUT", "/dav/d/f", &[("If", &cond)], b"2").code, 204);
    assert_eq!(app.send("PUT", "/dav/d/f", &[("If", "(<opaquelocktoken:made-up>)")], b"3").code, 412);
    assert_eq!(app.code("LOCK", "/dav/d/f", &[("If", &cond)]), 200, "refresh");
    assert_eq!(app.code("UNLOCK", "/dav/d/f", &[("Lock-Token", "<opaquelocktoken:made-up>")]), 409);
    assert_eq!(app.code("UNLOCK", "/dav/d/f", &[("Lock-Token", &token)]), 204);
    assert_eq!(app.put("/dav/d/f", b"4"), 204);

    // A folder's lock covers what is in it; a new name gets an empty file.
    let r = app.send("LOCK", "/dav/d", &[], LOCK);
    let cond = format!("<http://x/dav/d> ({})", r.header("lock-token").unwrap());
    assert_eq!(app.put("/dav/d/new", b"x"), 423);
    assert_eq!(app.send("PUT", "/dav/d/new", &[("If", &cond)], b"x").code, 201);
    assert_eq!(app.send("LOCK", "/dav/fresh", &[], LOCK).code, 201);
    assert_eq!(app.get("/dav/fresh"), b"");
}

#[test]
fn properties() {
    let s = server();
    let app = s.app("app", "", false);
    app.put("/dav/a%26b.md", b"12345");
    let ask = br#"<propfind xmlns="DAV:"><prop><getcontentlength/><getetag/><quota-used-bytes/><z:mine xmlns:z="urn:z"/></prop></propfind>"#;
    let t = app.send("PROPFIND", "/dav/a%26b.md", &[("Depth", "0")], ask).text();
    assert!(t.contains("<D:getcontentlength>5</D:getcontentlength>") && t.contains("<D:getetag>&quot;"), "{t}");
    assert!(t.contains(r#"<D:quota-used-bytes/><x:mine xmlns:x="urn:z"/></D:prop><D:status>HTTP/1.1 404"#), "{t}");
    let t = app.send("PROPFIND", "/dav/a%26b.md", &[("Depth", "0")], b"").text();
    assert!(t.contains("<D:displayname>a&amp;b.md</D:displayname>"), "{t}");
    let names = br#"<propfind xmlns="DAV:"><propname/></propfind>"#;
    assert!(app.send("PROPFIND", "/dav/a%26b.md", &[], names).text().contains("<D:getetag></D:getetag>"));

    assert_eq!(app.send("PROPFIND", "/dav/", &[], b"<broken").code, 400);
    let bomb = br#"<!DOCTYPE x [<!ENTITY a "b">]><propfind xmlns="DAV:"><allprop/></propfind>"#;
    assert_eq!(app.send("PROPFIND", "/dav/", &[], bomb).code, 400);
    assert_eq!(app.code("PROPFIND", "/dav/none", &[]), 404);

    let set = |ns: &str| format!(r#"<propertyupdate xmlns="DAV:"><set><prop><a:T xmlns:a="{ns}">1</a:T></prop></set></propertyupdate>"#);
    let windows = app.send("PROPPATCH", "/dav/a%26b.md", &[], set("urn:schemas-microsoft-com:").as_bytes());
    assert!(windows.code == 207 && windows.text().contains("200 OK"));
    assert!(app.send("PROPPATCH", "/dav/a%26b.md", &[], set("urn:z").as_bytes()).text().contains("403 Forbidden"));

    let o = app.send("OPTIONS", "/dav/", &[], b"");
    assert_eq!((o.code, o.header("dav")), (200, Some("1, 2")));
    assert_eq!(app.code("POST", "/dav/", &[]), 405);
}
