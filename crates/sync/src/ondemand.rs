//! Files on demand: the hook through which a platform keeps files from the
//! server as placeholders (name, size and times, no content) until they are
//! opened, the way OneDrive does. Windows implements it with the Cloud Files
//! API (`tide-cloud`); without a provider every file is downloaded in full.

use std::collections::HashMap;
use std::path::Path;

use tide_proto::Entry;

use crate::local::LocalFile;
use crate::state::Base;

pub trait OnDemand: Send {
    /// Makes `rel` a placeholder of `remote`: creates it, or turns what is
    /// there (unchanged since it was synced) into it, without content.
    /// `Ok(false)` asks the engine to download the content in full instead
    /// (the user wants the file kept on this device).
    fn place(&mut self, root: &Path, rel: &str, remote: &Entry) -> anyhow::Result<bool>;

    /// `rel` now holds the server's content of `base` (uploaded from here or
    /// downloaded in full): mark it as in sync.
    fn synced(&mut self, root: &Path, rel: &str, base: &Base) -> anyhow::Result<()>;

    /// After each scan of the folder, with its files and directories and
    /// what was last synced per path key: bring files to the availability
    /// the user asked for (download pinned ones, free unpinned ones) and
    /// adopt synced plain files.
    fn scanned(&mut self, _root: &Path, _files: &[LocalFile], _dirs: &[String], _bases: &HashMap<String, Base>) {}
}
