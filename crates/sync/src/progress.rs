//! What a pass is doing right now, and the way to interrupt it: shared by
//! the engine's thread, which writes it, and whoever shows it. A pass over
//! large files takes hours; its events only tell of files that are done.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The speed is the average over this long.
const WINDOW: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Step {
    /// Looking for changes on both sides.
    #[default]
    Checking,
    /// Reading a local file to find what the server lacks of it.
    Reading,
    Uploading,
    Downloading,
}

/// A moment of a pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    pub step: Step,
    /// The file at hand, "" for none.
    pub path: String,
    /// Bytes of it read, uploaded or downloaded, and its size.
    pub done: u64,
    pub size: u64,
    /// Files this pass is through with, and those it found to transfer in
    /// this direction, with their bytes (`bytes_done` counts the file at
    /// hand while it is transferred).
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Bytes per second over the network, lately.
    pub speed: u64,
}

/// A pass was told to stop ([`Progress::interrupt`]).
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

pub fn is_interrupted(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.downcast_ref::<Interrupted>().is_some())
}

#[derive(Default)]
struct State {
    now: Activity,
    /// Bytes of the files that are done.
    before: u64,
    /// Size of the file at hand.
    current: u64,
    /// Transfers within [`WINDOW`], oldest first.
    sent: VecDeque<(Instant, u64)>,
    since: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct Progress {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

impl Progress {
    /// What is going on, with the speed as of now.
    pub fn activity(&self) -> Activity {
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        trim(&mut s.sent, now);
        let bytes: u64 = s.sent.iter().map(|(_, n)| n).sum();
        let over = s.since.map_or(WINDOW, |t| (now - t).min(WINDOW)).max(Duration::from_secs(1));
        Activity { speed: (bytes as f64 / over.as_secs_f64()) as u64, ..s.now.clone() }
    }

    /// Makes the pass at hand stop at the next chunk (`true`), or lets
    /// passes run (`false`).
    pub fn interrupt(&self, stop: bool) {
        self.stop.store(stop, Ordering::Relaxed);
    }

    /// Fails once the pass is to stop.
    pub fn check(&self) -> anyhow::Result<()> {
        if self.stop.load(Ordering::Relaxed) { Err(Interrupted.into()) } else { Ok(()) }
    }

    /// Looking for changes; nothing is counted yet.
    pub(crate) fn begin(&self) {
        let mut s = self.state.lock().unwrap();
        s.now = Activity::default();
        (s.before, s.current) = (0, 0);
    }

    /// More files to transfer were found.
    pub(crate) fn expect(&self, files: u64, bytes: u64) {
        let mut s = self.state.lock().unwrap();
        s.now.files_total += files;
        s.now.bytes_total += bytes;
    }

    pub(crate) fn file(&self, step: Step, path: &str, size: u64) {
        let mut s = self.state.lock().unwrap();
        s.now.step = step;
        s.now.path = path.to_owned();
        (s.now.done, s.now.size, s.current) = (0, size, size);
        s.now.bytes_done = s.before;
    }

    /// `n` more bytes of the file are done, `wire` of them over the network.
    pub(crate) fn advance(&self, n: u64, wire: u64) {
        let mut s = self.state.lock().unwrap();
        s.now.done = (s.now.done + n).min(s.now.size);
        if s.now.step != Step::Reading {
            s.now.bytes_done = s.before + s.now.done;
        }
        if wire > 0 {
            let now = Instant::now();
            trim(&mut s.sent, now);
            if s.sent.is_empty() {
                // It started when the file (or the pause) began; the chunk
                // itself took some of that, at least.
                s.since = Some(now - Duration::from_secs(1));
            }
            s.sent.push_back((now, wire));
        }
    }

    /// The file at hand is through, whatever came of it.
    pub(crate) fn file_done(&self) {
        let mut s = self.state.lock().unwrap();
        s.before += s.current;
        s.current = 0;
        s.now.files_done += 1;
        s.now.bytes_done = s.before;
    }
}

fn trim(sent: &mut VecDeque<(Instant, u64)>, now: Instant) {
    while sent.front().is_some_and(|(t, _)| now - *t > WINDOW) {
        sent.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_files_and_bytes() {
        let p = Progress::default();
        p.begin();
        p.expect(2, 300);
        p.file(Step::Reading, "a", 100);
        p.advance(100, 0);
        assert_eq!((p.activity().done, p.activity().bytes_done), (100, 0));
        p.file(Step::Uploading, "a", 100);
        p.advance(60, 0); // The server had these.
        assert_eq!(p.activity().speed, 0);
        p.advance(40, 40);
        let a = p.activity();
        assert_eq!((a.done, a.bytes_done, a.files_done), (100, 100, 0));
        assert!(a.speed > 0);
        p.file_done();
        p.file(Step::Uploading, "b", 200);
        p.advance(50, 50);
        let a = p.activity();
        assert_eq!((a.path.as_str(), a.files_done, a.files_total), ("b", 1, 2));
        assert_eq!((a.bytes_done, a.bytes_total), (150, 300));
    }

    #[test]
    fn interrupts() {
        let p = Progress::default();
        assert!(p.check().is_ok());
        p.interrupt(true);
        assert!(is_interrupted(&p.check().unwrap_err()));
        p.interrupt(false);
        assert!(p.check().is_ok());
    }
}
