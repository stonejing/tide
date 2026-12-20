//! The desktop client's settings: `%APPDATA%\tide\config.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The server a new installation suggests; empty, the user types their own.
/// A build for one server's users sets `TIDE_SERVER`.
pub const DEFAULT_SERVER: &str = match option_env!("TIDE_SERVER") {
    Some(s) => s,
    None => "",
};

/// Where the first folder goes unless another is chosen: `Tide` in the
/// user's own folder.
pub fn default_local() -> String {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| PathBuf::from(h).join("Tide").display().to_string())
        .unwrap_or_default()
}

/// A local folder kept in sync with a server directory.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub local: String,
    /// The server directory, "" for the whole server.
    #[serde(default)]
    pub remote: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    pub server: String,
    pub token: String,
    /// Folders synced, the first the main one (made at setup).
    #[serde(default)]
    pub folders: Vec<Folder>,
    /// The single folder of earlier versions; read once into `folders`.
    #[serde(default, skip_serializing)]
    pub(crate) folder: String,
    #[serde(default)]
    pub paused: bool,
    /// Keep files from the server as placeholders until opened (Windows).
    #[serde(default = "yes")]
    pub on_demand: bool,
    /// Minimizing the window hides it to the tray.
    #[serde(default = "yes")]
    pub minimize_to_tray: bool,
}

fn yes() -> bool {
    true
}

fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("tide").join("config.json")
}

impl Default for Config {
    fn default() -> Self {
        Config {
            server: String::new(),
            token: String::new(),
            folders: Vec::new(),
            folder: String::new(),
            paused: false,
            on_demand: true,
            minimize_to_tray: true,
        }
    }
}

impl Config {
    pub fn load() -> Option<Config> {
        if crate::preview::on() {
            return crate::preview::config();
        }
        let text = std::fs::read_to_string(path()).ok()?;
        let mut c: Config = serde_json::from_str(&text).ok()?;
        if c.folders.is_empty() && !c.folder.is_empty() {
            c.folders.push(Folder { local: std::mem::take(&mut c.folder), remote: String::new() });
        }
        Some(c)
    }

    pub fn save(&self) -> std::io::Result<()> {
        if crate::preview::on() {
            return Ok(());
        }
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, serde_json::to_string_pretty(self).unwrap_or_default())
    }

    pub fn complete(&self) -> bool {
        !self.server.is_empty() && !self.token.is_empty() && !self.folders.is_empty()
    }
}

/// Lower-cased, without `\\?\` or a trailing separator, for comparing.
fn norm(p: &str) -> String {
    let s = p.trim().to_lowercase().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned();
    s.trim_end_matches('\\').to_owned()
}

/// Is one of the two folders the other or inside it?
pub fn nested(a: &str, b: &str) -> bool {
    let (a, b) = (norm(a), norm(b));
    let inside = |i: &str, o: &str| i == o || (i.starts_with(o) && i[o.len()..].starts_with('\\'));
    inside(&a, &b) || inside(&b, &a)
}

/// Why `folders` cannot be synced together, if they cannot.
pub fn check(folders: &[Folder]) -> Result<(), String> {
    if folders.is_empty() {
        return Err("至少要同步一个文件夹".into());
    }
    for (i, f) in folders.iter().enumerate() {
        if f.local.trim().is_empty() || !Path::new(&f.local).is_dir() {
            return Err(format!("文件夹不存在：{}", f.local));
        }
        for g in &folders[i + 1..] {
            if nested(&f.local, &g.local) {
                return Err(format!("{} 和 {} 互相包含，不能同时同步", f.local, g.local));
            }
            if f.remote.to_lowercase() == g.remote.to_lowercase() {
                return Err(format!("{} 和 {} 对应了服务器上的同一个位置", f.local, g.local));
            }
        }
    }
    Ok(())
}

/// A server directory for a newly added local folder: its name, made unique.
pub fn remote_for(local: &str, taken: &[Folder]) -> String {
    let base = Path::new(local)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| local.chars().filter(|c| c.is_alphanumeric()).collect());
    let base = if base.is_empty() { "文件夹".to_string() } else { base };
    let used = |name: &str| taken.iter().any(|f| f.remote.to_lowercase() == name.to_lowercase());
    if !used(&base) {
        return base;
    }
    (2..).map(|n| format!("{base} {n}")).find(|n| !used(n)).unwrap()
}

/// A server address as typed: `drive.example.com/` → `https://drive.example.com`.
pub fn clean_server(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("请填写服务器地址，比如 https://drive.example.com".into());
    }
    let s = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    match s.split_once("://") {
        Some((scheme @ ("http" | "https"), host))
            if !host.trim_matches('/').is_empty() && !host.contains(char::is_whitespace) =>
        {
            Ok(format!("{scheme}://{}", host.trim_end_matches('/')))
        }
        _ => Err("服务器地址要以 https:// 或 http:// 开头".into()),
    }
}

/// A server directory as typed: `/文档/工作/` → `文档/工作`, "" for the whole server.
pub fn clean_remote(s: &str) -> Result<String, String> {
    let r = s.trim().replace('\\', "/");
    let r = r.trim_matches('/').to_string();
    if r.is_empty() || tide_proto::valid_path(&r) {
        Ok(r)
    } else {
        Err(format!("服务器上的目录名不能用：{r}"))
    }
}

/// Checks a local folder's path, creating the folder if it is not there yet.
pub fn ensure_local(local: &str) -> Result<(), String> {
    let p = Path::new(local);
    if local.trim().is_empty() {
        return Err("请选择下载到本机的位置".into());
    }
    if !p.is_absolute() {
        return Err(format!("本机位置要写完整路径，比如 D:\\Tide（现在是 {local}）"));
    }
    if !p.is_dir() {
        std::fs::create_dir_all(p).map_err(|e| format!("创建 {local} 失败：{e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_are_cleaned() {
        assert_eq!(clean_server(" https://drive.example.com/ ").unwrap(), "https://drive.example.com");
        assert_eq!(clean_server("drive.example.com").unwrap(), "https://drive.example.com");
        assert_eq!(clean_server("http://192.168.1.5:18130").unwrap(), "http://192.168.1.5:18130");
        assert!(clean_server(" ").is_err());
        assert!(clean_server("ftp://a").is_err());
        assert!(clean_server("https://").is_err());
    }

    #[test]
    fn remotes_are_cleaned() {
        assert_eq!(clean_remote(" /文档/工作/ ").unwrap(), "文档/工作");
        assert_eq!(clean_remote(r"文档\工作").unwrap(), "文档/工作");
        assert_eq!(clean_remote("/").unwrap(), "");
        assert!(clean_remote("a/CON").is_err());
    }
}
