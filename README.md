<div align="center">

# Tide

**Ultra-lightweight self-hosted sync drive & personal cloud — written in Rust.**

*OneDrive-style Windows On-Demand Files · FastCDC block-level dedup · Embedded Web UI · Share Links · Scoped WebDAV — all in one single binary under 150 MB RAM.*

[![CI](https://github.com/stonejing/tide/actions/workflows/ci.yml/badge.svg)](https://github.com/stonejing/tide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/stonejing/tide)](https://github.com/stonejing/tide/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**English** · [简体中文](README.zh-CN.md) · [Deployment Guide](docs/部署.md) · [User Guide](docs/使用说明.md)

<br>

<img src="docs/images/desktop.png" alt="Tide Windows Desktop Client" width="820">

</div>

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/web.png" alt="Tide Embedded Web UI" width="100%">
      <br><sub><b>Zero-dependency Web UI</b> — global search, sorting, batch ZIP, chunked upload, WebDAV &amp; GC console</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/share.png" alt="Tide Public Share Link" width="100%">
      <br><sub><b>Public Share Links</b> — read-only file &amp; folder sharing with optional password, expiry &amp; inline preview</sub>
    </td>
  </tr>
</table>

---

## Why Tide?

Most self-hosted drives force an uncomfortable trade-off: **Nextcloud / OwnCloud** require PHP, databases, Redis, and gigabytes of RAM just to sync your personal files; **Syncthing** is lightweight and reliable, but has no central Web UI, no Windows On-Demand placeholders, no WebDAV, and no share links.

**Tide** combines the best of both worlds for individuals who want a fast, rock-solid personal cloud that runs effortlessly on a \$3/month VPS, a Raspberry Pi, or a home NAS:

| Capability | **Tide** | Nextcloud | Seafile | Syncthing |
| --- | :---: | :---: | :---: | :---: |
| **Memory footprint** | **~20–150 MB** | 500 MB – 2 GB+ | 300 MB – 1 GB | ~50–150 MB |
| **Server deployment** | **1 binary / 1 container** | App + DB + Redis | Multi-service stack | 1 binary |
| **Windows On-Demand Files** *(Explorer cloud icons)* | **Native (Cloud Files API)** | Beta / Heavy | SeaDrive client | ❌ |
| **Block-level delta sync & dedup** | **FastCDC + BLAKE3** | Whole-file | ✅ | Block-level |
| **Built-in Web UI & media preview** | **Zero-dep embedded** | ✅ | ✅ | ❌ |
| **Public Share Links** *(password + expiry)* | **✅** | ✅ | ✅ | ❌ |
| **Scoped WebDAV** *(Obsidian / Zotero / rclone)* | **✅** | ✅ | Extra service | ❌ |
| **Zero lock-in plain-file export** | **`tide-server export`** | Plain files | FUSE / export | Plain files |

---

## Quick Start

Your files live strictly on your own machine — Tide has no central cloud service.

### Try It in 30 Seconds (Docker, no domain needed)

```bash
docker run -d --name tide -p 18130:18130 -v tide-data:/data ghcr.io/stonejing/tide-server:latest
docker exec tide tide-server token
```

Open `http://localhost:18130` (or `http://<your-lan-ip>:18130`) and sign in with the printed token.

### Production Deployment (Automatic HTTPS with Docker + Caddy)

Point your domain's DNS to your server (ports `80` and `443` open), then run:

```bash
mkdir tide && cd tide
base=https://raw.githubusercontent.com/stonejing/tide/main/deploy
curl -fsSLO $base/docker-compose.yml
curl -fsSL $base/.env.example -o .env
nano .env                                      # set TIDE_DOMAIN to your domain
docker compose up -d
docker compose exec tide tide-server token     # print your access token
```

### Bare-Metal Linux (One-Line systemd Installer)

```bash
curl -fsSL https://raw.githubusercontent.com/stonejing/tide/main/deploy/install.sh | sudo sh
```

- Verifies SHA256 checksums, creates a dedicated `tide` user, generates a token, enables systemd, and binds `127.0.0.1:18130` (put Caddy or nginx in front, or pass `--listen 0.0.0.0:18130` for LAN).
- Re-running the same command upgrades safely and automatically rolls back if the new binary fails health checks.

### NAS & No-Public-IP Friendly (Synology / fnOS / 1Panel / Cloudflare Tunnel / Tailscale)

- **Automatic permissions**: Set `PUID` and `PGID` (default `10001:10001`) and bind any host folder to `/data` — the container automatically aligns directory ownership on startup.
- **Panel-friendly env config**: Pass `TIDE_TOKEN` directly as an environment variable if you prefer configuring via Docker UI panels.
- **Cloudflare Tunnel / Proxy compatible**: Web uploads over 4 MiB automatically upload in 4 MiB chunks with retry, so large files work smoothly behind Cloudflare's 100 MB proxy cap.

### Install the Client

1. **Windows Desktop (On-Demand Sync)**: Download `Tide-Setup-<version>.exe` from [Releases](https://github.com/stonejing/tide/releases/latest), install (no admin required), and enter your server URL and token.
2. **CLI Client (Linux & Windows)**: Download `tide-cli` from [Releases](https://github.com/stonejing/tide/releases/latest) for headless servers or scripting:
   ```bash
   TIDE_TOKEN=<your-token> ./tide --server https://your-domain --folder ~/Tide
   ```
3. **macOS / Mobile**: Open your server URL in any browser — the Web UI works as a responsive **PWA** ("Add to Home Screen").

> See [docs/部署.md](docs/部署.md) for reverse-proxy templates, offline installs, and NAS recipes, and [docs/使用说明.md](docs/使用说明.md) for day-to-day usage.

---

## Key Features

### Native Windows On-Demand Files (Like OneDrive)
- Registers sync folders through the **Windows Cloud Files API** (`crates/cloud`).
- Remote files appear instantly in File Explorer as zero-byte placeholders with native status badges (cloud = online-only, green check = available locally, solid check = always keep).
- Right-click **Always keep on this device** or **Free up space** directly in Explorer.
- Sync multiple folders to different server directories without duplicating files; coexists cleanly with OneDrive-managed folders.

### Fast, Conflict-Safe Incremental Sync
- **Content-defined chunking (FastCDC + BLAKE3)**: Files are split into ~1 MiB chunks (`256 KiB` – `4 MiB`). Edits only transfer changed chunks; identical content across files and versions is stored once.
- **Instant push via long polling**: Clients follow a global monotonic change sequence (`GET /api/changes?since=N&wait=50`) with near-zero idle overhead.
- **Optimistic concurrency & three-way merge**: Concurrent edits never silently overwrite each other — conflicting local edits are preserved as `name (conflict device time).ext` and uploaded so neither version is lost. Edit always wins over delete.
- **Custom `.tideignore`**: Drop a `.tideignore` file (gitignore-style rules: `node_modules/`, `*.log`, `/dist/`, `!important.log`) in your sync root to skip build artifacts and caches without deleting already-synced files on the server.
- **Safety nets**: Atomic temp-file writes, remote deletions go to the Windows Recycle Bin, refuses to wipe the server if a mounted drive suddenly appears empty, and skips files modified within the last 2 seconds.

### Zero-Dependency Embedded Web UI & Online Management
- Compiled straight into the `tide-server` binary — zero CDN calls, automatic Light/Dark mode, and PWA manifest.
- **Full file management**: Global filename search across the whole drive, sortable columns, drag-and-drop file/folder upload, **4 MiB resumable chunked uploads**, multi-select batch Move / Delete / **streaming ZIP download**, and one-click folder ZIP download.
- **Rich in-browser preview & editing**:
  - Rendered **Markdown** (tables, task lists, relative links & images), code/text/JSON (auto-formatted, UTF-8 + GBK detection), image gallery with `←`/`→` keyboard navigation, PDF, audio, and video (including **MPEG-TS to HLS** playback via embedded `hls.js`).
  - Online text/Markdown editor with `Ctrl+S` save and optimistic conflict detection.
- **History & Trash**: Keeps recent versions per file (default 10) and deleted files in Trash (default 30 days) with one-click restore or permanent purge.
- **Built-in Web Admin Console**: View storage usage & dedup savings, trigger manual GC, and create/revoke WebDAV passwords directly from the browser.

### Public Share Links
- Share any file or entire folder via read-only `/s/<id>` links without ever exposing your main access token.
- Optional **password protection** (salted BLAKE3), **expiration** (1d / 7d / 30d / permanent), download counter, in-browser preview, and streaming ZIP download for shared folders.
- Manage and instantly revoke active links in the Web UI's **Shares** tab.

### Scoped WebDAV
- Built-in WebDAV server at `/dav/` for **Obsidian**, **Zotero**, **rclone**, and custom scripts.
- Issue per-app credentials scoped to a specific folder and/or **read-only** mode — via the Web UI or CLI (`tide-server dav add obsidian --dir Notes --read-only`).

### Zero Lock-In & Data Integrity Tools
Your data is never trapped inside Tide's chunk store:
```bash
# Reconstruct every live file into a plain directory tree (safe while running)
tide-server --data /srv/tide export /mnt/backup/plain-files

# Verify every stored chunk against its BLAKE3 hash (detect bit-rot)
tide-server --data /srv/tide verify

# Zero-downtime online hot backup of the SQLite index (VACUUM INTO)
tide-server --data /srv/tide backup /mnt/backup/tide-2026.db
```

---

## Configuration Reference

All server options can be set via CLI flags or environment variables:

| Environment Variable | CLI Flag | Default | Description |
| --- | --- | --- | --- |
| `TIDE_DATA` | `--data` | `/srv/tide` (`/data` in Docker) | Index (`tide.db`) and chunk store (`chunks/`) |
| `TIDE_LISTEN` | `serve --listen` | `127.0.0.1:18130` (`0.0.0.0:18130` in Docker) | Bind address and port |
| `TIDE_TOKEN` | `--token` | *(unset)* | Fixed access token (16+ chars); overrides token file |
| `TIDE_TOKEN_FILE` | `--token-file` | `/etc/tide/token` (`/data/token` in Docker) | Path to auto-generated access token file |
| `TIDE_HISTORY_VERSIONS` | `--history-versions` | `10` | Previous versions retained per file |
| `TIDE_TRASH_DAYS` | `--trash-days` | `30` | Days deleted files stay in Trash before GC |
| `PUID` / `PGID` | *(Docker only)* | `10001` / `10001` | UID/GID used to own `/data` and run `tide-server` |

---

## Scope & Known Limitations

Tide is deliberately designed to stay tiny, predictable, and maintenance-free:

- **Single primary user**: One main access token for full sync (use **Share Links** to send files to others, and **Scoped WebDAV** passwords for apps or read-only folder access).
- **Empty folders**: Visible in Web UI and WebDAV, but desktop sync only syncs folders once they contain files.
- **Desktop GUI**: Pre-built installer currently ships for Windows 10/11 (Cloud Files API); Linux and Windows CLI sync clients are provided in Releases.

---

## Project Layout & Building from Source

```text
crates/
  proto/    Shared wire protocol and cross-platform path validation rules
  server/   Single-binary server: chunk store, SQLite index, change feed, Web UI, Share Links, WebDAV, streaming ZIP
  sync/     Client sync engine: FastCDC chunking, .tideignore, three-way merge, background runner
  cloud/    Windows Cloud Files API (on-demand placeholders & Explorer integration)
  cli/      Headless CLI sync client (`tide`)
desktop/    Windows desktop app (nsh UI, separate Cargo workspace)
deploy/     systemd installer, Dockerfile, docker-compose, Caddy & nginx configs
```

Build and test:

```bash
# Run all workspace tests (server, Web UI, Share Links, WebDAV, sync engine, Cloud Files API on Windows)
cargo test --workspace --locked

# Build Linux server binary (Web UI is embedded)
cargo build --release -p tide-server

# Run Windows desktop client
cargo run --release --manifest-path desktop/Cargo.toml
```

> Tip for UI development on Windows: run debug builds with `TIDE_PREVIEW=overview,dark` (see `desktop/src/preview.rs`) to preview with mock data without touching real config or Windows sync roots.

---

## License

[MIT](LICENSE)
