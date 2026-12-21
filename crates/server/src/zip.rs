//! Streaming, zero-dependency uncompressed (STORE) ZIP writer.
//!
//! Uses ZIP data descriptors (general purpose bit 3) and UTF-8 names (bit 11)
//! so entries can be streamed one chunk at a time with O(1) memory — well
//! within `MemoryMax=150M` — without pre-computing CRC-32 over the whole file.
//! Supports ZIP64 when an entry or the archive exceeds 4 GiB or 65,535 files.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use tide_proto::Entry;
use tokio::sync::mpsc;

use crate::Server;
use crate::web::percent_encode;

/// One file to include in the archive.
pub(crate) struct ZipItem {
    /// Path inside the ZIP archive, `/`-separated, no leading slash.
    pub name: String,
    pub entry: Entry,
}

/// Builds a streaming `application/zip` response containing `items`.
pub(crate) fn stream_zip(server: Arc<Server>, filename: &str, items: Vec<ZipItem>) -> Response {
    let (tx, rx) = mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::spawn(async move {
        if let Err(e) = write_zip(server, items, &tx).await {
            let _ = tx.send(Err(e)).await;
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = (
        [
            (header::CONTENT_TYPE, "application/zip"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        Body::from_stream(stream),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename*=UTF-8''{}",
        percent_encode(filename)
    )) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

struct CentralEntry {
    name: Vec<u8>,
    crc32: u32,
    size: u64,
    offset: u64,
    dos_time: u16,
    dos_date: u16,
}

async fn write_zip(
    server: Arc<Server>,
    items: Vec<ZipItem>,
    tx: &mpsc::Sender<std::io::Result<Bytes>>,
) -> std::io::Result<()> {
    let mut offset: u64 = 0;
    let mut central = Vec::with_capacity(items.len());

    for item in items {
        let name = item.name.into_bytes();
        let (dos_time, dos_date) = unix_ms_to_dos(item.entry.mtime);
        let local_offset = offset;

        // Local file header with bit 3 (data descriptor) + bit 11 (UTF-8).
        let mut lfh = Vec::with_capacity(30 + name.len());
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
        lfh.extend_from_slice(&45u16.to_le_bytes()); // version needed (4.5 for ZIP64 compat)
        lfh.extend_from_slice(&0x0808u16.to_le_bytes()); // flags: bit 3 + bit 11
        lfh.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
        lfh.extend_from_slice(&dos_time.to_le_bytes());
        lfh.extend_from_slice(&dos_date.to_le_bytes());
        lfh.extend_from_slice(&0u32.to_le_bytes()); // crc32 (in descriptor)
        lfh.extend_from_slice(&0u32.to_le_bytes()); // comp size (in descriptor)
        lfh.extend_from_slice(&0u32.to_le_bytes()); // uncomp size (in descriptor)
        lfh.extend_from_slice(&(name.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes()); // extra len
        lfh.extend_from_slice(&name);
        offset += lfh.len() as u64;
        if tx.send(Ok(Bytes::from(lfh))).await.is_err() {
            return Ok(());
        }

        // Stream chunks one at a time while computing CRC-32.
        let mut crc = Crc32::new();
        let mut written: u64 = 0;
        let paths: Vec<PathBuf> = item.entry.chunks.iter().map(|c| server.chunk_path(&c.h)).collect();
        for chunk_path in paths {
            let data = tokio::fs::read(&chunk_path).await?;
            crc.update(&data);
            written += data.len() as u64;
            offset += data.len() as u64;
            if tx.send(Ok(Bytes::from(data))).await.is_err() {
                return Ok(());
            }
        }
        let crc32 = crc.finalize();

        // Data descriptor (ZIP64 if size >= u32::MAX, else standard 32-bit).
        let mut dd = Vec::with_capacity(24);
        dd.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        dd.extend_from_slice(&crc32.to_le_bytes());
        if written >= u32::MAX as u64 {
            dd.extend_from_slice(&written.to_le_bytes());
            dd.extend_from_slice(&written.to_le_bytes());
        } else {
            dd.extend_from_slice(&(written as u32).to_le_bytes());
            dd.extend_from_slice(&(written as u32).to_le_bytes());
        }
        offset += dd.len() as u64;
        if tx.send(Ok(Bytes::from(dd))).await.is_err() {
            return Ok(());
        }

        central.push(CentralEntry {
            name,
            crc32,
            size: written,
            offset: local_offset,
            dos_time,
            dos_date,
        });
    }

    // Central directory + EOCD (with ZIP64 when needed).
    let cd_offset = offset;
    let mut tail = Vec::new();
    for c in &central {
        let need_size64 = c.size >= u32::MAX as u64;
        let need_off64 = c.offset >= u32::MAX as u64;
        let mut extra = Vec::new();
        if need_size64 || need_off64 {
            let mut body = Vec::new();
            if need_size64 {
                body.extend_from_slice(&c.size.to_le_bytes());
                body.extend_from_slice(&c.size.to_le_bytes());
            }
            if need_off64 {
                body.extend_from_slice(&c.offset.to_le_bytes());
            }
            extra.extend_from_slice(&0x0001u16.to_le_bytes()); // ZIP64 tag
            extra.extend_from_slice(&(body.len() as u16).to_le_bytes());
            extra.extend_from_slice(&body);
        }

        tail.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // signature
        tail.extend_from_slice(&45u16.to_le_bytes()); // version made by
        tail.extend_from_slice(&45u16.to_le_bytes()); // version needed
        tail.extend_from_slice(&0x0808u16.to_le_bytes()); // flags
        tail.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
        tail.extend_from_slice(&c.dos_time.to_le_bytes());
        tail.extend_from_slice(&c.dos_date.to_le_bytes());
        tail.extend_from_slice(&c.crc32.to_le_bytes());
        tail.extend_from_slice(&if need_size64 { u32::MAX } else { c.size as u32 }.to_le_bytes());
        tail.extend_from_slice(&if need_size64 { u32::MAX } else { c.size as u32 }.to_le_bytes());
        tail.extend_from_slice(&(c.name.len() as u16).to_le_bytes());
        tail.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        tail.extend_from_slice(&0u16.to_le_bytes()); // comment len
        tail.extend_from_slice(&0u16.to_le_bytes()); // disk number
        tail.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        tail.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        tail.extend_from_slice(&if need_off64 { u32::MAX } else { c.offset as u32 }.to_le_bytes());
        tail.extend_from_slice(&c.name);
        tail.extend_from_slice(&extra);
    }

    let cd_size = tail.len() as u64;
    let count = central.len() as u64;
    let need_zip64 = count >= u16::MAX as u64 || cd_size >= u32::MAX as u64 || cd_offset >= u32::MAX as u64;
    if need_zip64 {
        let eocd64_offset = cd_offset + cd_size;
        // ZIP64 EOCD
        tail.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        tail.extend_from_slice(&44u64.to_le_bytes());
        tail.extend_from_slice(&45u16.to_le_bytes());
        tail.extend_from_slice(&45u16.to_le_bytes());
        tail.extend_from_slice(&0u32.to_le_bytes());
        tail.extend_from_slice(&0u32.to_le_bytes());
        tail.extend_from_slice(&count.to_le_bytes());
        tail.extend_from_slice(&count.to_le_bytes());
        tail.extend_from_slice(&cd_size.to_le_bytes());
        tail.extend_from_slice(&cd_offset.to_le_bytes());
        // ZIP64 EOCD Locator
        tail.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        tail.extend_from_slice(&0u32.to_le_bytes());
        tail.extend_from_slice(&eocd64_offset.to_le_bytes());
        tail.extend_from_slice(&1u32.to_le_bytes());
    }

    // Standard EOCD
    tail.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&(count.min(u16::MAX as u64) as u16).to_le_bytes());
    tail.extend_from_slice(&(count.min(u16::MAX as u64) as u16).to_le_bytes());
    tail.extend_from_slice(&(cd_size.min(u32::MAX as u64) as u32).to_le_bytes());
    tail.extend_from_slice(&(cd_offset.min(u32::MAX as u64) as u32).to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes()); // comment len

    let _ = tx.send(Ok(Bytes::from(tail))).await;
    Ok(())
}

/// IEEE 802.3 CRC-32.
struct Crc32(u32);

impl Crc32 {
    fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    fn update(&mut self, data: &[u8]) {
        const TABLE: [u32; 256] = {
            let mut t = [0u32; 256];
            let mut i = 0;
            while i < 256 {
                let mut c = i as u32;
                let mut k = 0;
                while k < 8 {
                    c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                    k += 1;
                }
                t[i] = c;
                i += 1;
            }
            t
        };
        let mut c = self.0;
        for &b in data {
            c = TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
        self.0 = c;
    }

    fn finalize(self) -> u32 {
        !self.0
    }
}

/// Converts Unix milliseconds (UTC) into DOS (time, date) for ZIP headers.
fn unix_ms_to_dos(ms: i64) -> (u16, u16) {
    let secs = (ms / 1000).max(315_532_800); // clamp to 1980-01-01
    let days = secs / 86_400;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u16;
    let year = (if month <= 2 { y + 1 } else { y }).clamp(1980, 2107) as u16;

    let dos_time = ((hour as u16) << 11) | ((min as u16) << 5) | ((sec as u16) >> 1);
    let dos_date = ((year - 1980) << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_vector() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn dos_datetime_encodes_known_date() {
        // 2026-06-15 12:30:20 UTC
        let ms = 1_781_526_620_000i64;
        let (t, d) = unix_ms_to_dos(ms);
        assert_eq!((d >> 9) + 1980, 2026);
        assert_eq!((d >> 5) & 0xF, 6);
        assert_eq!(d & 0x1F, 15);
        assert_eq!(t >> 11, 12);
        assert_eq!((t >> 5) & 0x3F, 30);
        assert_eq!((t & 0x1F) * 2, 20);
    }
}
