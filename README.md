# Tide

超轻量的增量同步盘：Linux 服务端 + Windows 客户端，全部用 Rust 写。思路和坚果云、Seafile、OneDrive 一样：本地有一个同步文件夹，改动会自动双向同步；另外附带一个网页端，用来浏览、上传、下载、找回文件。

日常使用、服务器维护和找回文件的步骤见 [docs/使用说明.md](docs/使用说明.md)。

```
crates/
  proto/    协议类型和路径规则（服务端和客户端共用）
  server/   服务端：块存储 + SQLite 索引 + 变更流 + 网页前端（web/index.html 编进二进制）
  sync/     客户端同步引擎：扫描、切块、三方合并、传输、后台服务
  cli/      命令行客户端 `tide`（无界面运行或调试用）
desktop/    Windows 桌面客户端（nsh 界面，单独的 cargo workspace）
deploy/     systemd 服务文件和 nginx 站点模板
```

## 工作原理

- **按内容切块**：文件用 FastCDC 切成约 1 MiB 的块（最小 256 KiB，最大 4 MiB），以 BLAKE3 哈希命名存储。文件改了一部分时只上传变化的那几块；不同文件里相同的内容只存一份。下载时也会先复用本地旧版本里已有的块。
- **变更流**：服务端每次改动（新版本或删除）都分配一个全局递增的版本号。客户端记住自己读到哪个版本（游标），通过 `GET /api/changes?since=N&wait=50` 长轮询拿到新改动，服务端有变化时几乎立刻推到客户端，空闲时开销很小。
- **乐观并发**：提交时带上本地版本是基于哪个服务端版本改出来的（`base_version`）。如果服务端在这期间已经有了新版本，就返回 409，不会覆盖别人的修改。
- **三方合并**：客户端在本地 SQLite 里记录每个文件上次和服务端一致时的状态（版本、哈希、本地大小和修改时间），据此判断是哪一边改了：
  - 只有一边改了：采用改动的那一边。
  - 两边改成了相同内容：什么也不做。
  - 两边改得不一样：服务端的版本保留原文件名，本地版本另存为 `名字 (conflict 设备名 时间).扩展名`，然后也上传上去，两份都不丢。
  - 一边编辑、另一边删除：保留编辑后的文件。
- **安全措施**：
  - 下载先写到临时文件，写完再改名替换，任何时候都不会出现写了一半的文件。
  - 服务端删除文件后，本地对应的文件移到回收站，不直接删除。
  - 文件夹突然变空（比如移动硬盘没插好）时拒绝把删除同步上去。
  - 有文件读不到时，这一轮不同步删除。
  - 最近 2 秒内被修改过的文件先跳过，等下一轮再传。
- **历史版本和回收站**：每个文件在服务端保留最近 10 个历史版本，删除的文件在回收站保留 30 天，网页端可以下载或恢复。不再被引用的块会被自动清理（每 6 小时检查一次）。
- **网页端预览**：点文件名直接在浏览器里看：Markdown 在浏览器里排版，文本、代码、JSON、图片、PDF、音视频都能直接打开，视频可以拖进度。TS 视频由服务端找出关键帧的位置，列成 HLS 播放列表，再由内嵌的 [hls.js](https://github.com/video-dev/hls.js) 播放。渲染和转封装全在浏览器里完成，服务端只负责传文件。
- **Windows 文件名规则**：服务端拒绝 Windows 上不能用的文件名（如 `<>:"|?*`、`CON` 等保留名、以点或空格结尾）。只差大小写的两个路径视为同一个文件。

## 服务端

```bash
cargo build --release -p tide-server        # 在 Linux 上编译，或交叉编译到 x86_64-unknown-linux-musl
sudo install -m755 target/release/tide-server /usr/local/bin/
sudo useradd -r -s /usr/sbin/nologin tide
sudo mkdir -p /srv/tide /etc/tide && sudo chown tide:tide /srv/tide
openssl rand -base64 24 | sudo tee /etc/tide/token >/dev/null
sudo chown tide /etc/tide/token && sudo chmod 600 /etc/tide/token
sudo cp deploy/tide-server.service /etc/systemd/system/ && sudo systemctl enable --now tide-server
```

前面用 nginx 反向代理，模板见 `deploy/nginx-site.conf`。域名不要开 Cloudflare 代理，否则大文件上传会被它的请求大小上限拦下。

- 网页端：`https://你的域名/`，用 `/etc/tide/token` 里的令牌登录。
- WebDAV：`https://你的域名/dav/`，给其他程序读写文件用。每个程序用 `tide-server --data /srv/tide dav add 名字 [--dir 文件夹] [--read-only]` 单独发密码，`dav list` 查看，`dav remove 名字` 吊销；要用 `tide` 用户运行（`sudo -u tide`）。
- 手动清理：`tide-server --data /srv/tide --token-file /etc/tide/token gc`

## 客户端

```powershell
cargo run --release -p tide-cli -- --server https://你的域名 --token-file token.txt --folder D:\Tide
```

加 `--once` 只同步一轮就退出。桌面客户端在 `desktop/` 下，用 `cargo run --release --manifest-path desktop/Cargo.toml` 启动；`desktop/installer/build.ps1` 打包成安装程序（需要 NSIS）。默认连接的服务器写在 `desktop/src/config.rs` 的 `DEFAULT_SERVER`，编译时设环境变量 `TIDE_SERVER` 可以换成别的。

改界面时用预览模式：调试版设了环境变量 `TIDE_PREVIEW`（比如 `overview,dark`，取值见 `desktop/src/preview.rs`）就只显示假数据，不读写设置、不联网，也不碰 Windows 的同步根。不要用“换一个 `%APPDATA%`”的办法试运行：启动时会注销设置里没有的同步根，正在用的那些也会被注销。

### 多个同步文件夹

桌面端第一次连接和点侧边栏的“+”添加文件夹时，都可以浏览服务器上的目录，选一个同步到本机的某个位置（不填就是整个服务器；命令行用 `--remote 目录名`）。可以添加多个文件夹；对应整个服务器的那个会跳过其他文件夹对应的目录，同一份文件不会在本机同步两遍。OneDrive 管理的文件夹（比如被 OneDrive 接管的“文档”）也能添加：Windows 不允许同步根嵌套，这类文件夹完整同步，不做按需下载。

### 按需下载（Windows，和 OneDrive 一样）

桌面端默认把同步文件夹注册成 Windows 的云文件同步根（`crates/cloud`，基于 Cloud Files API）：

- 服务器上的文件先以占位符出现：有名字、大小、日期，不占空间；打开时才从服务器下载
- 资源管理器里有状态图标（云 = 仅在线，绿勾 = 本机有）；每个文件夹在导航栏里有自己的入口（Windows 注册同步根时自动加的，已打开的资源管理器窗口要重开才看得到）
- 右键“始终保留在此设备上”会下载并一直保留；“释放空间”把内容删掉、留下占位符
- 同步文件夹必须在 NTFS 分区上，且不能放在 AppData/Temp 里；不满足时自动退回为全量下载
- 应用退出后占位符还在，但打不开，直到 Tide 再次运行
- 设置页里可以关掉按需下载、最小化到托盘、开机自启，以及“断开此电脑”（会移除本机的占位符，已下载的文件保留）

## 测试

```powershell
cargo test
```

`crates/cloud/tests/ondemand.rs` 在真实的 Cloud Files API 上测试：占位符、打开时下载、释放空间、始终保留、服务器更新、本地编辑上传、删除。

`crates/server/tests/dav.rs` 通过真实的 HTTP 测试 WebDAV：密码和权限范围、上传下载和断点读取、条件请求、文件夹、复制和移动、锁、属性。

`crates/sync/tests/sync.rs` 会在进程内启动一个真实的服务端，用两个客户端各自的临时文件夹跑这些场景：双向同步、只上传改动的块、删除同步、冲突副本、编辑优先于删除、两边新建了内容相同的文件、文件夹被清空时的保护、错误的令牌、忽略临时文件和锁文件。

## 还没做的

- 空文件夹不会同步（只同步文件）
- 网页端上传大文件时不支持断点续传（客户端同步按块传，中断后已经传完的块不用重传）
- 只有一个令牌，也就是只支持一个用户
