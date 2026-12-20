//! MPEG-TS (`.ts`) videos for the web UI. Browsers do not play them as they
//! are, but a player can take them in pieces: this finds where a file can be
//! cut (at keyframes, about every ten seconds) and lists the pieces as an HLS
//! playlist of byte ranges. Nothing is converted, and only a small part of
//! the file is read: from each wanted cut to the next keyframe.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

const PACKET: usize = 188;
/// Bytes read at a time: whole packets.
const BLOCK: usize = 512 * PACKET;
/// PTS ticks per second; they wrap at 33 bits.
const CLOCK: f64 = 90_000.0;
const PTS_MASK: u64 = (1 << 33) - 1;
const PIECE_SECS: f64 = 10.0;
const MAX_PIECES: u64 = 500;
/// Piece size when the file's times make no sense.
const PIECE_BYTES: u64 = 4 * 1024 * 1024;
/// How much of the file's start may precede its stream tables and first
/// picture.
const HEAD: u64 = 8 * 1024 * 1024;
/// How much of its end is searched for the last time.
const TAIL: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Piece {
    pub start: u64,
    pub len: u64,
    pub secs: f64,
    /// Its times do not follow on from the piece before (joined recordings).
    pub jump: bool,
}

/// Why a file cannot be played in pieces.
#[derive(Debug, PartialEq)]
pub(crate) enum Unfit {
    /// Not a transport stream.
    NotTs,
    /// Its video is in a format no browser decodes (MPEG-2, VC-1).
    Codec,
}

/// A file in the chunk store, read at any offset.
pub(crate) struct Source {
    /// Each chunk's file and the offset of its end.
    chunks: Vec<(PathBuf, u64)>,
    open: Option<(usize, File)>,
}

impl Source {
    pub fn new(chunks: impl Iterator<Item = (PathBuf, u64)>) -> Self {
        let mut end = 0;
        let chunks = chunks
            .map(|(path, n)| {
                end += n;
                (path, end)
            })
            .collect();
        Source { chunks, open: None }
    }

    fn size(&self) -> u64 {
        self.chunks.last().map_or(0, |c| c.1)
    }

    /// Up to `len` bytes from `at`; fewer only at the end of the file.
    fn read(&mut self, mut at: u64, len: usize) -> io::Result<Vec<u8>> {
        let len = (len as u64).min(self.size().saturating_sub(at)) as usize;
        let mut buf = vec![0; len];
        let mut done = 0;
        while done < len {
            let i = self.chunks.partition_point(|c| c.1 <= at);
            let start = if i == 0 { 0 } else { self.chunks[i - 1].1 };
            let n = (len - done).min((self.chunks[i].1 - at) as usize);
            if self.open.as_ref().is_none_or(|(open, _)| *open != i) {
                self.open = Some((i, File::open(&self.chunks[i].0)?));
            }
            let file = &mut self.open.as_mut().expect("opened above").1;
            file.seek(SeekFrom::Start(at - start))?;
            file.read_exact(&mut buf[done..done + n])?;
            done += n;
            at += n as u64;
        }
        Ok(buf)
    }
}

/// Where packets start in `b`: a sync byte at every packet after it, three at
/// least.
fn sync(b: &[u8]) -> Option<usize> {
    (0..PACKET.min(b.len())).find(|&i| {
        let heads = b[i..].iter().step_by(PACKET).take(5);
        heads.len() >= 3 && heads.clone().all(|&x| x == 0x47)
    })
}

/// Is this a transport stream (and not, say, TypeScript)?
pub(crate) fn is_ts(source: &mut Source) -> io::Result<bool> {
    Ok(sync(&source.read(0, 6 * PACKET)?).is_some())
}

struct Packet<'a> {
    pid: u16,
    /// A table or a frame starts here.
    starts: bool,
    /// Flagged as a point to start decoding from.
    random_access: bool,
    payload: &'a [u8],
}

fn packet(p: &[u8]) -> Packet<'_> {
    let mut at = 4;
    let mut random_access = false;
    if p[3] & 0x20 != 0 {
        random_access = p[4] > 0 && p[5] & 0x40 != 0;
        at += 1 + p[4] as usize;
    }
    let payload = if p[3] & 0x10 != 0 { p.get(at..).unwrap_or_default() } else { &[] };
    Packet { pid: pid_at(p, 1), starts: p[1] & 0x40 != 0, random_access, payload }
}

fn pid_at(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i] & 0x1f, b[i + 1]])
}

/// The time of the frame that starts in this payload, and its first bytes.
fn pes(p: &[u8]) -> Option<(u64, &[u8])> {
    if p.len() < 14 || p[..3] != [0, 0, 1] || p[7] & 0x80 == 0 {
        return None;
    }
    let pts = ((p[9] as u64 >> 1) & 7) << 30
        | (p[10] as u64) << 22
        | (p[11] as u64 >> 1) << 15
        | (p[12] as u64) << 7
        | (p[13] as u64 >> 1);
    Some((pts, p.get(9 + p[8] as usize..).unwrap_or_default()))
}

/// Calls `f` with each packet from `at` to `end` and its offset, until it
/// returns true. Finds its place again after damage.
fn scan(source: &mut Source, mut at: u64, end: u64, mut f: impl FnMut(u64, Packet) -> bool) -> io::Result<()> {
    while at < end {
        let block = source.read(at, BLOCK)?;
        if block.len() < PACKET {
            break;
        }
        let mut i = 0;
        while i + PACKET <= block.len() && at + (i as u64) < end {
            if block[i] != 0x47 {
                i += sync(&block[i..]).unwrap_or(PACKET);
                continue;
            }
            if f(at + i as u64, packet(&block[i..i + PACKET])) {
                return Ok(());
            }
            i += PACKET;
        }
        at += i as u64;
    }
    Ok(())
}

/// One table section, put together from the packets that carry it.
#[derive(Default)]
struct Section(Vec<u8>);

impl Section {
    /// The section's content (after the length, without the checksum) once
    /// it is complete.
    fn add(&mut self, p: &Packet) -> Option<&[u8]> {
        if p.starts {
            let skip = 1 + *p.payload.first()? as usize;
            self.0 = p.payload.get(skip..)?.to_vec();
        } else if !self.0.is_empty() {
            self.0.extend_from_slice(p.payload);
        }
        let len = length_at(&self.0, 1)?;
        self.0.get(3..3 + len)?.get(..len.checked_sub(4)?)
    }
}

/// The 12-bit length at `i`.
fn length_at(b: &[u8], i: usize) -> Option<usize> {
    Some((*b.get(i)? as usize & 0x0f) << 8 | *b.get(i + 1)? as usize)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Codec {
    H264,
    H265,
    OtherVideo,
    Audio,
}

/// The stream to cut along.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Track {
    pid: u16,
    codec: Codec,
}

impl Track {
    /// The program's video or, without one, its first audio.
    fn of(pmt: &[u8]) -> Option<Track> {
        let mut audio = None;
        let mut i = 9 + length_at(pmt, 7)?;
        while i + 5 <= pmt.len() {
            let pid = pid_at(pmt, i + 1);
            match pmt[i] {
                0x1b => return Some(Track { pid, codec: Codec::H264 }),
                0x24 => return Some(Track { pid, codec: Codec::H265 }),
                0x01 | 0x02 | 0x10 | 0xea => return Some(Track { pid, codec: Codec::OtherVideo }),
                0x03 | 0x04 | 0x0f | 0x11 | 0x81 | 0x87 => {
                    audio = audio.or(Some(Track { pid, codec: Codec::Audio }));
                }
                _ => {}
            }
            i += 5 + length_at(pmt, i + 3)?;
        }
        audio
    }

    fn find(source: &mut Source, from: u64) -> io::Result<Option<Track>> {
        let (mut pat, mut pmt) = (Section::default(), Section::default());
        let (mut pmt_pid, mut track) = (None, None);
        scan(source, from, HEAD, |_, p| {
            if p.pid == 0 {
                if let Some(table) = pat.add(&p) {
                    // Program 0 is the network table, not a program.
                    let mut programs = table.get(5..).unwrap_or_default().chunks_exact(4);
                    pmt_pid = programs.find(|e| e[..2] != [0, 0]).map(|e| pid_at(e, 2));
                }
            } else if Some(p.pid) == pmt_pid {
                track = pmt.add(&p).and_then(Track::of);
            }
            track.is_some()
        })?;
        Ok(track)
    }

    /// Can decoding start with the frame that starts in this packet?
    fn is_key(&self, p: &Packet, frame: &[u8]) -> bool {
        // Not every muxer sets the flag: look for the parameter sets or the
        // whole picture that open a keyframe.
        let nal = |test: fn(u8) -> bool| frame.windows(4).any(|w| w[..3] == [0, 0, 1] && test(w[3]));
        p.random_access
            || match self.codec {
                Codec::H264 => nal(|b| matches!(b & 0x1f, 5 | 7)),
                Codec::H265 => nal(|b| matches!((b >> 1) & 0x3f, 16..=21 | 32 | 33)),
                Codec::OtherVideo => false,
                Codec::Audio => true,
            }
    }

    /// The first point in `from..end` to cut at, and its time.
    fn cut(&self, source: &mut Source, from: u64, end: u64) -> io::Result<Option<(u64, u64)>> {
        let mut found = None;
        scan(source, from, end, |at, p| {
            if p.pid == self.pid
                && p.starts
                && let Some((pts, frame)) = pes(p.payload)
                && self.is_key(&p, frame)
            {
                found = Some((at, pts));
            }
            found.is_some()
        })?;
        Ok(found)
    }
}

/// Seconds from one time to a later one.
fn between(from: u64, to: u64) -> f64 {
    (to.wrapping_sub(from) & PTS_MASK) as f64 / CLOCK
}

/// The pieces of a transport stream, which cover it from its first keyframe
/// to its end.
pub(crate) fn pieces(source: &mut Source) -> io::Result<Result<Vec<Piece>, Unfit>> {
    let size = source.size();
    let Some(first) = sync(&source.read(0, 6 * PACKET)?) else { return Ok(Err(Unfit::NotTs)) };
    let first = first as u64;
    let whole = Ok(Ok(vec![Piece { start: 0, len: size, secs: PIECE_SECS, jump: false }]));
    let Some(track) = Track::find(source, first)? else { return whole };
    if track.codec == Codec::OtherVideo {
        return Ok(Err(Unfit::Codec));
    }
    let Some((key, start_pts)) = track.cut(source, first, HEAD)? else { return whole };
    // A recording that begins between keyframes: players would wait at the
    // start for a picture that never comes. Skip to the first one there is.
    let mut start = 0;
    scan(source, first, key, |_, p| {
        if p.pid == track.pid && p.starts {
            start = key;
        }
        start > 0
    })?;
    let aligned = |at: u64| first + at.saturating_sub(first) / PACKET as u64 * PACKET as u64;

    // The last time. Frames are not stored in the order of their times.
    let mut end_pts: Option<u64> = None;
    scan(source, aligned(size.saturating_sub(TAIL)), size, |_, p| {
        if p.pid == track.pid
            && p.starts
            && let Some((pts, _)) = pes(p.payload)
            && end_pts.is_none_or(|e| between(e, pts) < 3600.0)
        {
            end_pts = Some(pts);
        }
        false
    })?;
    let end_pts = end_pts.unwrap_or(start_pts);

    // Under 2 KB/s is no video: the times jump somewhere.
    let total = between(start_pts, end_pts);
    let count = if total * 2000.0 < size as f64 { (total / PIECE_SECS) as u64 } else { size / PIECE_BYTES };
    let step = (size / count.clamp(1, MAX_PIECES)).max(PACKET as u64);
    let mut cuts = vec![(start, start_pts)];
    let mut target = step;
    while target + step / 2 < size {
        // With no keyframe before the next target, the piece is longer.
        if let Some(cut) = track.cut(source, aligned(target), (target + step).min(size))?
            && cut.0 > cuts[cuts.len() - 1].0
        {
            cuts.push(cut);
        }
        target += step;
    }

    let spans: Vec<(u64, u64, f64)> = cuts
        .iter()
        .enumerate()
        .map(|(i, &(at, pts))| {
            let (end, next) = cuts.get(i + 1).copied().unwrap_or((size, end_pts));
            (at, end - at, between(pts, next))
        })
        .collect();
    let sane = spans.iter().filter(|s| s.2 > 0.0 && s.2 < 600.0);
    let (bytes, secs) = sane.fold((0, 0.0), |(b, t), s| (b + s.1, t + s.2));
    let rate = if secs > 0.0 { bytes as f64 / secs } else { PIECE_BYTES as f64 / PIECE_SECS };
    let mut jump = false;
    let mut out = Vec::with_capacity(spans.len());
    for (start, len, secs) in spans {
        let guess = len as f64 / rate;
        let off = secs <= 0.0 || secs > 10.0 * guess + 30.0;
        out.push(Piece { start, len, secs: if off { guess.max(0.1) } else { secs }, jump });
        jump = off;
    }
    Ok(Ok(out))
}

/// The HLS playlist of a file at `url` cut into `pieces`.
pub(crate) fn playlist(url: &str, pieces: &[Piece]) -> String {
    let longest = pieces.iter().map(|p| p.secs).fold(1.0, f64::max).ceil();
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:{longest}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n"
    );
    for p in pieces {
        if p.jump {
            out += "#EXT-X-DISCONTINUITY\n";
        }
        let _ = writeln!(out, "#EXTINF:{:.3},\n#EXT-X-BYTERANGE:{}@{}\n{url}", p.secs, p.len, p.start);
    }
    out + "#EXT-X-ENDLIST\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(out: &mut Vec<u8>, pid: u16, starts: bool, key: bool, payload: &[u8]) {
        out.extend([0x47, (starts as u8) << 6 | (pid >> 8) as u8, pid as u8, 0x30]);
        let fill = PACKET - 6 - payload.len();
        out.extend([1 + fill as u8, if key { 0x40 } else { 0 }]);
        out.extend(std::iter::repeat_n(0xff, fill));
        out.extend(payload);
    }

    fn table(body: &[u8]) -> Vec<u8> {
        let mut t = vec![0, 0, 0xb0, body.len() as u8 + 4];
        t.extend(body);
        t.extend([0; 4]); // The checksum, which is not looked at.
        t
    }

    /// `secs` of one frame a second, 100 packets each, every other one a
    /// keyframe, the first at `pts`. Keyframes are flagged, or else show only
    /// by what is in them.
    fn video(secs: u64, pts: u64, flagged: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..secs {
            put(&mut out, 0, true, false, &table(&[0, 1, 0xc1, 0, 0, 0, 1, 0xe1, 0x00]));
            let streams = [0, 1, 0xc1, 0, 0, 0xe1, 0x01, 0xf0, 0, 0x0f, 0xe1, 0x02, 0xf0, 0, 0x1b, 0xe1, 0x01, 0xf0, 0];
            put(&mut out, 0x100, true, false, &table(&streams));
            let t = (pts + i * 90_000) & PTS_MASK;
            let key = i % 2 == 0;
            let mut frame = vec![0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5];
            frame.extend([
                0x21 | (t >> 29 & 0x0e) as u8,
                (t >> 22) as u8,
                1 | (t >> 14 & 0xfe) as u8,
                (t >> 7) as u8,
                1 | (t << 1 & 0xfe) as u8,
            ]);
            frame.extend([0, 0, 0, 1, if key { 0x67 } else { 0x41 }, 1, 2, 3]);
            put(&mut out, 0x101, true, key && flagged, &frame);
            for _ in 0..97 {
                put(&mut out, 0x101, false, false, &[0x55; 100]);
            }
        }
        out
    }

    /// Stored in chunks that do not line up with packets.
    fn cut(data: &[u8]) -> Vec<Piece> {
        let dir = tempfile::tempdir().unwrap();
        let chunks = data.chunks(100_003).enumerate().map(|(i, c)| {
            let path = dir.path().join(i.to_string());
            std::fs::write(&path, c).unwrap();
            (path, c.len() as u64)
        });
        let pieces = pieces(&mut Source::new(chunks)).unwrap().unwrap();
        // Nothing left out, nothing twice.
        let mut at = pieces[0].start;
        for p in &pieces {
            assert_eq!(p.start, at);
            at += p.len;
        }
        assert_eq!(at, data.len() as u64);
        pieces
    }

    #[test]
    fn cuts_at_keyframes() {
        for flagged in [true, false] {
            // The times wrap in the middle.
            let data = video(60, PTS_MASK - 25 * 90_000, flagged);
            let pieces = cut(&data);
            assert_eq!(pieces[0].start, 0);
            assert!((4..=7).contains(&pieces.len()), "{pieces:?}");
            for p in &pieces[1..] {
                let frame = packet(&data[p.start as usize..][..PACKET]);
                assert!(frame.pid == 0x101 && frame.starts && frame.payload.contains(&0x67));
            }
            assert!(pieces.iter().all(|p| !p.jump && p.secs < 20.0), "{pieces:?}");
            let total: f64 = pieces.iter().map(|p| p.secs).sum();
            assert!((total - 59.0).abs() < 0.01, "{total}");
        }
    }

    #[test]
    fn begins_between_keyframes() {
        let frame = 100 * PACKET;
        let data = video(60, 0, true)[frame..].to_vec();
        let pieces = cut(&data);
        // The frame at the start is not a keyframe; the next one, after its
        // two tables, is.
        assert_eq!(pieces[0].start, (frame + 2 * PACKET) as u64);
        let total: f64 = pieces.iter().map(|p| p.secs).sum();
        assert!((total - 57.0).abs() < 0.01, "{total}");
    }

    #[test]
    fn joined_recordings() {
        let mut data = video(400, 90_000 * 5000, true);
        data.extend(b"damage"); // Packets no longer line up with the start.
        data.extend(video(400, 0, true));
        let pieces = cut(&data);
        assert_eq!(pieces.iter().filter(|p| p.jump).count(), 1, "{pieces:?}");
        let total: f64 = pieces.iter().map(|p| p.secs).sum();
        assert!((total - 800.0).abs() < 80.0, "{total}");
    }

    #[test]
    fn other_files() {
        for data in ["", "G", "export const a = 1;\n", &"let x: number;\n".repeat(400)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("x");
            std::fs::write(&path, data).unwrap();
            let mut source = Source::new(std::iter::once((path, data.len() as u64)));
            assert_eq!(pieces(&mut source).unwrap(), Err(Unfit::NotTs));
            assert!(!is_ts(&mut source).unwrap());
        }
    }
}
