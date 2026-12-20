//! What the web page's video preview asks of the server.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

const TOKEN: &str = "test-token-0123456789";

fn request(addr: SocketAddr, method: &str, path: &str, range: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut c = TcpStream::connect(addr).unwrap();
    let range = if range.is_empty() { String::new() } else { format!("Range: {range}\r\n") };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n{range}\r\n",
        body.len()
    );
    c.write_all(head.as_bytes()).unwrap();
    c.write_all(body).unwrap();
    let mut all = Vec::new();
    c.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(all[..end].to_vec()).unwrap().to_ascii_lowercase();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), head, all[end + 4..].to_vec())
}

#[test]
fn ranges_and_ts() {
    let data = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let s = tide_server::Server::open(data.path(), TOKEN.into()).unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move { axum::serve(listener, tide_server::router(s)).await.unwrap() });
    let get = |path: &str, range: &str| request(addr, "GET", path, range, b"");
    let put = |name: &str, body: &[u8]| assert_eq!(request(addr, "PUT", &format!("/api/upload?path={name}"), "", body).0, 200);

    let movie: Vec<u8> = (0..3_000_000u32).flat_map(|i| i.to_le_bytes()).collect();
    put("a.mp4", &movie);
    let (code, head, body) = get("/api/file?path=a.mp4&inline=1", "bytes=5000000-5000099");
    assert_eq!((code, &body[..]), (206, &movie[5_000_000..5_000_100]));
    assert!(head.contains("content-range: bytes 5000000-5000099/12000000") && head.contains("content-type: video/mp4"), "{head}");
    let (code, head, body) = get("/api/file?path=a.mp4", "");
    assert!(code == 200 && body == movie, "{head}");
    assert!(head.contains("accept-ranges: bytes") && head.contains("content-disposition: attachment"), "{head}");
    assert_eq!(get("/api/file?path=a.mp4", "bytes=12000000-").0, 416);
    assert_eq!(get("/api/file?path=none.mp4", "").0, 404);

    // TypeScript stays text.
    put("code.ts", "export const answer = 42;\n".repeat(100).as_bytes());
    assert_eq!(get("/api/playlist?path=code.ts", "").0, 415);
    assert!(get("/api/file?path=code.ts&inline=1", "").1.contains("content-type: text/plain"));

    // Packets with nothing known in them: one piece, pinned to the version.
    let mut packet = [0xffu8; 188];
    packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    put("v%20%23.ts", &packet.repeat(50));
    assert!(get("/api/file?path=v%20%23.ts&inline=1", "").1.contains("content-type: video/mp2t"));
    let (code, head, body) = get("/api/playlist?path=v%20%23.ts", "");
    let body = String::from_utf8(body).unwrap();
    assert!(code == 200 && head.contains("application/vnd.apple.mpegurl"), "{head}");
    assert!(body.contains("#EXT-X-BYTERANGE:9400@0\n/api/file?path=v%20%23.ts&version="), "{body}");
}
