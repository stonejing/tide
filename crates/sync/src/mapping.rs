//! Where a local folder lives on the server.
//!
//! A folder maps to a server directory (`remote`, "" for the whole server)
//! and leaves out directories other folders on this computer sync
//! (`exclude`): with the whole server in `D:\Tide` and `Documents` mapped
//! to `/文档`, `D:\Tide` skips `/文档` so nothing is synced twice.
//!
//! The engine works in local paths (relative to its folder, `/`-separated)
//! and maps at the edges: entries from the server on the way in, commits
//! and deletions on the way out.

use tide_proto::path_key;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mapping {
    /// The server directory, `/`-separated without leading or trailing
    /// `/`; "" for the server's root.
    pub remote: String,
    /// Server directories (full paths) this folder leaves out.
    pub exclude: Vec<String>,
}

fn clean(dir: &str) -> String {
    dir.trim_matches('/').to_owned()
}

/// Is `path` the directory `dir` or inside it (ignoring case)?
pub fn within(path: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    let (p, d) = (path_key(path), path_key(dir));
    p == d || (p.starts_with(&d) && p[d.len()..].starts_with('/'))
}

impl Mapping {
    pub fn new(remote: &str, exclude: impl IntoIterator<Item = String>) -> Self {
        Self {
            remote: clean(remote),
            exclude: exclude.into_iter().map(|d| clean(&d)).filter(|d| !d.is_empty()).collect(),
        }
    }

    fn excluded(&self, remote_path: &str) -> bool {
        self.exclude.iter().any(|d| within(remote_path, d))
    }

    /// The local path of a server path, if it belongs to this folder.
    pub fn to_local(&self, remote_path: &str) -> Option<String> {
        if self.excluded(remote_path) {
            return None;
        }
        if self.remote.is_empty() {
            return Some(remote_path.to_owned());
        }
        if !within(remote_path, &self.remote) || path_key(remote_path) == path_key(&self.remote) {
            return None;
        }
        Some(remote_path.chars().skip(self.remote.chars().count() + 1).collect())
    }

    /// The server path of a local path.
    pub fn to_remote(&self, local_path: &str) -> String {
        if self.remote.is_empty() { local_path.to_owned() } else { format!("{}/{local_path}", self.remote) }
    }

    /// Is this local path one this folder leaves to another?
    pub fn excludes_local(&self, local_path: &str) -> bool {
        self.excluded(&self.to_remote(local_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_both_ways() {
        let root = Mapping::new("", ["文档".to_string()]);
        assert_eq!(root.to_local("a/b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(root.to_local("文档/x.txt"), None);
        assert_eq!(root.to_local("文档x/y.txt").as_deref(), Some("文档x/y.txt"));
        assert!(root.excludes_local("文档/x.txt"));

        let docs = Mapping::new("/文档/", []);
        assert_eq!(docs.to_local("文档/x.txt").as_deref(), Some("x.txt"));
        assert_eq!(docs.to_local("文档/Sub/x.txt").as_deref(), Some("Sub/x.txt"));
        assert_eq!(docs.to_local("文档"), None);
        assert_eq!(docs.to_local("other/x.txt"), None);
        assert_eq!(docs.to_remote("Sub/x.txt"), "文档/Sub/x.txt");

        let case = Mapping::new("Docs", []);
        assert_eq!(case.to_local("DOCS/a.txt").as_deref(), Some("a.txt"));
    }
}
