//! The tide client: keeps a local folder and the server in step.
//!
//! - [`api`]: the HTTP API
//! - [`state`]: what both sides last agreed on, per file (the merge base)
//! - [`local`]: scanning, chunking and writing files in the folder
//! - [`mapping`]: which server directory a folder syncs with
//! - [`engine`]: one sync pass (pull remote changes, push local ones)
//! - [`ondemand`]: the hook for placeholders (files on demand)
//! - [`progress`]: what a pass is doing right now
//! - [`runner`]: the background service a GUI or CLI starts: file watching,
//!   long polling, retries, status

pub mod api;
pub mod engine;
pub mod local;
pub mod mapping;
pub mod ondemand;
pub mod progress;
pub mod runner;
pub mod state;

pub use engine::{Engine, Event, EventKind, PassStats};
pub use mapping::Mapping;
pub use ondemand::OnDemand;
pub use progress::{Activity, Step};
pub use runner::{Phase, Settings, Snapshot, SyncHandle};
