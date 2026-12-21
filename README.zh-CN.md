<div align="center">

# Tide

**超轻量的自托管个人同步盘 & 私有网盘，全部用 Rust 编写。**

*类 OneDrive 的 Windows 原生按需下载 · FastCDC 块级增量去重 · 零依赖内置网页端 · 外链分享 · 目录级 WebDAV —— 单二进制，内存占用低于 150 MB。*

[![CI](https://github.com/stonejing/tide/actions/workflows/ci.yml/badge.svg)](https://github.com/stonejing/tide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/stonejing/tide)](https://github.com/stonejing/tide/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) · **简体中文** · [部署说明](docs/部署.md) · [使用说明](docs/使用说明.md)

<br>

<img src="docs/images/desktop.png" alt="Tide Windows 桌面客户端" width="820">

</div>

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/web.png" alt="Tide 内置网页端" width="100%">
      <br><sub><b>零依赖内置网页端</b> — 全盘搜索、排序、批量流式 ZIP、4 MiB 分片上传、WebDAV 与空间管理</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/share.png" alt="Tide 外链分享页" width="100%">
      <br><sub><b>外链分享页</b> — 文件与文件夹只读分享，支持提取码、有效期、在线预览与打包下载</sub>
    </td>
  </tr>
</table>

---

## 为什么选择 Tide？

自建个人网盘一直有一个尴尬的断层：**Nextcloud / OwnCloud** 需要 PHP、数据库、Redis 和动辄上 GB 的内存；**Syncthing** 足够轻量稳定，但没有中心网页端、没有 Windows 按需下载占位符、没有 WebDAV，也不能生成分享外链。

**Tide** 专为想在低配 VPS、树莓派或家庭 NAS 上省心运行个人同步盘的人打造：

| 能力 | **Tide** | Nextcloud | Seafile | Syncthing |
| --- | :---: | :---: | :---: | :---: |
| **内存占用** | **~20–150 MB** | 500 MB – 2 GB+ | 300 MB – 1 GB | ~50–150 MB |
| **部署复杂度** | **单二进制 / 单容器** | 应用 + 数据库 + Redis | 多组件栈 | 单二进制 |
| **Windows 原生按需下载** *(资源管理器云图标)* | **原生 Cloud Files API** | 较重 / 实验性 | 需额外客户端 | ❌ |
| **块级增量同步与去重** | **FastCDC + BLAKE3** | 整文件 | ✅ | 块级 |
| **内置网页端与在线预览** | **零外部依赖编入二进制** | ✅ | ✅ | ❌ |
| **外链分享** *(提取码 + 有效期)* | **✅** | ✅ | ✅ | ❌ |
| **目录级 WebDAV** *(Obsidian / Zotero / rclone)* | **✅** | ✅ | 需单独组件 | ❌ |
| **数据零锁定（无损导出普通文件）** | **`tide-server export`** | 普通文件 | 需 FUSE / 导出 | 普通文件 |

---

## 快速开始

文件完全存在你自己的机器上，没有任何公共服务器。

### 30 秒极速试跑（Docker，无需域名）

```bash
docker run -d --name tide -p 18130:18130 -v tide-data:/data ghcr.io/stonejing/tide-server:latest
docker exec tide tide-server token
```

浏览器打开 `http://localhost:18130`（或 `http://<局域网IP>:18130`），用刚才打印的令牌登录即可体验。

### 生产环境部署（Docker + Caddy 自动 HTTPS）

将域名解析到服务器并放行 `80` / `443` 端口：

```bash
mkdir tide && cd tide
base=https://raw.githubusercontent.com/stonejing/tide/main/deploy
curl -fsSLO $base/docker-compose.yml
curl -fsSL $base/.env.example -o .env
nano .env                                      # 把 TIDE_DOMAIN 改成你的域名
docker compose up -d
docker compose exec tide tide-server token     # 查看访问令牌
```

### Linux 裸机一键安装（systemd）

```bash
curl -fsSL https://raw.githubusercontent.com/stonejing/tide/main/deploy/install.sh | sudo sh
```

- 自动核对 SHA256 校验和、创建专用系统用户、生成访问令牌、配置开机自启，默认监听 `127.0.0.1:18130`（配 Caddy/nginx 即可上 HTTPS，局域网直连可加 `--listen 0.0.0.0:18130`）。
- 以后升级直接再跑一遍同一条命令，数据与令牌不动，新版本起不来会自动回滚。

### NAS 与无公网 IP 友好（群晖 / 飞牛 / 1Panel / Cloudflare Tunnel / Tailscale）

- **告别宿主机权限报错**：容器启动时自动根据 `PUID`/`PGID`（默认 `10001:10001`）对齐 `/data` 目录权限，NAS 图形界面直接挂宿主机文件夹即可运行。
- **面板环境变量友好**：支持直接通过 `TIDE_TOKEN` 环境变量设定令牌，无需进容器查文件。
- **兼容 Cloudflare Tunnel / 代理**：网页端大于 4 MiB 的文件自动按 4 MiB 分片上传并支持单片失败重试，轻松绕过 Cloudflare 的 100 MB 单请求上限。

### 安装客户端

1. **Windows 桌面端（原生按需下载）**：在 [Releases](https://github.com/stonejing/tide/releases/latest) 下载 `Tide-Setup-版本号.exe`（无需管理员权限），填好服务器地址和令牌即可开始同步。
2. **命令行客户端（Linux & Windows）**：在同一发布页下载 `tide-cli`，适合无界面主机或定时脚本：
   ```bash
   TIDE_TOKEN=你的令牌 ./tide --server https://你的域名 --folder ~/Tide
   ```
3. **macOS / 手机**：直接用浏览器访问网页端，支持 **PWA 添加到主屏幕**。

> 详细部署、离线安装、反向代理与 NAS 配置见 [docs/部署.md](docs/部署.md)；日常功能与排障见 [docs/使用说明.md](docs/使用说明.md)。

---

## 核心特性

### 1. Windows 原生按需下载（和 OneDrive 一样）
- 基于 Windows **Cloud Files API**（`crates/cloud`）把同步文件夹注册为系统云文件同步根。
- 远端文件先以不占空间的占位符出现在资源管理器里，自带原生状态图标（☁ 仅在线、✓ 本机已有、绿底白勾始终保留），双击打开时才实时下载。
- 直接在资源管理器右键「始终保留在此设备上」或「释放空间」。
- 支持同时添加多个同步文件夹映射到服务器不同目录，且能安全兼容 OneDrive 接管的文件夹。

### 2. 高效且不丢数据的增量同步引擎
- **内容定义切块（FastCDC + BLAKE3）**：文件按约 1 MiB 切块（256 KiB – 4 MiB），改了一小段只传变化的块；不同文件和历史版本间相同内容全局去重。
- **长轮询实时推送**：基于全局递增版本号（`GET /api/changes?since=N&wait=50`），改动秒级同步，空闲时几乎零消耗。
- **乐观并发 + 三方合并**：两边同时修改绝不静默覆盖，本地版本会另存为 `文件名 (conflict 设备名 时间).扩展名` 一并上传；一边改一边删时保留编辑版本。
- **自定义忽略规则（`.tideignore`）**：在同步目录根目录放置 `.tideignore`（支持 `node_modules/`、`*.log`、`/dist/`、`!important.log` 等类 `.gitignore` 语法），跳过代码依赖和构建缓存，且不会误删服务器上已同步的文件。
- **多重防呆保护**：下载先写临时文件再原子替换；远端删除本地文件移入 Windows 回收站；挂载盘突然变空时拒绝把删除同步上去；2 秒内刚修改的文件延后同步。

### 3. 零外部依赖的内置网页端 & 在线管理中心
- 整个前端直接编译进 `tide-server` 二进制，无需任何外部 CDN，自动跟随系统浅色/深色主题。
- **完整网盘操作**：全盘文件名实时搜索、按名称/大小/修改时间排序、拖拽上传文件与文件夹、**4 MiB 分片断点续传**、多选批量移动/删除/**流式 ZIP 打包下载**、单文件夹一键打包 ZIP 下载。
- **丰富的浏览器内预览与编辑**：
  - **Markdown** 原生排版（表格、任务列表、相对路径图片与文档内链）、文本/代码/JSON（自动格式化，支持 UTF-8 与 GBK 自动识别）、图片浏览（支持键盘 `←`/`→` 切换）、PDF、音视频播放（含 `.ts` 视频实时转 HLS 播放，内嵌 `hls.js`）。
  - 在线文本/Markdown 编辑器，支持 `Ctrl+S` 保存与并发冲突检测。
- **历史版本与回收站**：每个文件保留最近 N 个历史版本（默认 10），删除文件在回收站保留 N 天（默认 30 天），支持一键恢复、彻底删除或清空回收站。
- **网页端管理中心**：查看文件数/实际块占用与去重节省比例、一键手动触发垃圾回收（GC）、在线增删 WebDAV 应用密码，日常运维无需 SSH。

### 4. 外链分享（Share Links）
- 对任意文件或整个文件夹一键生成只读分享链接（`/s/<id>`），无需交出主令牌。
- 支持可选**提取码（加盐 BLAKE3 校验）**、**有效期（1 天 / 7 天 / 30 天 / 永久）**、下载计数、在线预览，以及分享文件夹直接打包 ZIP 下载。
- 在网页端「分享」页签统一查看与一键取消。

### 5. 目录级 WebDAV
- 内置 WebDAV 服务（`/dav/`），直接对接 **Obsidian、Zotero、rclone** 等工具。
- 支持为每个应用签发独立密码、限定可见目录及**只读权限**，可在网页端「管理」页或命令行随时增删，无需重启服务。

### 6. 数据零锁定与完整性校验
你永远不用担心文件被锁死在块存储格式里：

```bash
# 随时将全部文件无损导出为普通目录树（服务运行期间也可执行）
tide-server --data /srv/tide export /mnt/backup/plain-files

# 逐块校验 BLAKE3 哈希，及时发现硬盘静默损坏（bit-rot）
tide-server --data /srv/tide verify

# SQLite 在线热备份（VACUUM INTO），无需停止服务
tide-server --data /srv/tide backup /mnt/backup/tide-2026.db
```

---

## 环境变量与配置参考

| 环境变量 | 命令行参数 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `TIDE_DATA` | `--data` | `/srv/tide`（Docker 为 `/data`） | 索引 `tide.db` 与块存储 `chunks/` 目录 |
| `TIDE_LISTEN` | `serve --listen` | `127.0.0.1:18130`（Docker 为 `0.0.0.0:18130`） | 监听地址和端口 |
| `TIDE_TOKEN` | `--token` | *(未设置)* | 直接指定访问令牌（至少 16 位），优先于令牌文件 |
| `TIDE_TOKEN_FILE` | `--token-file` | `/etc/tide/token`（Docker 为 `/data/token`） | 自动生成/读取的令牌文件路径 |
| `TIDE_HISTORY_VERSIONS` | `--history-versions` | `10` | 每个文件保留的历史版本份数 |
| `TIDE_TRASH_DAYS` | `--trash-days` | `30` | 回收站文件保留天数 |
| `PUID` / `PGID` | *(仅 Docker)* | `10001` / `10001` | 容器内自动对齐 `/data` 目录权限并降权运行的 UID/GID |

---

## 适用边界与已知限制

Tide 刻意保持克制、简单与低维护成本：

- **单主用户定位**：同步主令牌只有一个（给他人发文件请使用**外链分享**；给其他应用或只读目录访问请使用**WebDAV 独立密码**）。
- **空文件夹不同步**：网页端和 WebDAV 里可见，放入文件后会同步到桌面客户端。
- **桌面图形客户端**：目前预编译安装包仅提供 Windows 10/11 版；Linux 与 Windows 均提供命令行同步客户端 `tide`。

---

## 代码结构与从源码编译

```text
crates/
  proto/    协议类型与跨平台路径规则（服务端和客户端共用）
  server/   单二进制服务端：块存储、SQLite 索引、变更流、网页端、外链分享、WebDAV、流式 ZIP
  sync/     客户端同步引擎：FastCDC 切块、.tideignore、三方合并、传输与后台调度
  cloud/    Windows Cloud Files API（按需下载占位符与资源管理器集成）
  cli/      命令行同步客户端 `tide`
desktop/    Windows 桌面客户端（nsh 界面，独立 Cargo workspace）
deploy/     Linux 安装脚本、Dockerfile、docker-compose、Caddy 与 nginx 配置
```

```bash
# 运行全部测试（服务端、网页操作、外链分享、WebDAV、同步引擎、Windows 按需下载）
cargo test --workspace --locked

# 编译 Linux 服务端（网页端已编进二进制）
cargo build --release -p tide-server

# 运行 Windows 桌面端
cargo run --release --manifest-path desktop/Cargo.toml
```

> 改桌面端界面时可用预览模式：调试版设置环境变量 `TIDE_PREVIEW=overview,dark`（取值见 `desktop/src/preview.rs`），只展示假数据，不读写配置，也不影响本机已注册的同步根。

---

## 开源协议

[MIT](LICENSE)
