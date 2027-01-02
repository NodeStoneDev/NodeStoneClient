# NodeStoneClient

NodeStone 生态的 Minecraft Java 版下载 / 做种客户端。0.5 起直接依赖 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 的 Rust 核心 `nodestone-core`（底层只保留一层很薄的 C++ 引擎 shim 对接魔改 libtorrent 2.1.3，按 NCP v0.12 用清单里的 `web_seed_mirrors` 做多源聚合 WebSeed），CLI、daemon 与吞吐矩阵都是原生 Rust。

功能定位：**下载 Minecraft → 持续做种 → 作为 seeder 参与 BitTorrent v2 / DHT / PEX → 自动跟随清单更新并做种最新版本**。一个数据目录对应一个常驻 daemon（唯一打开 SDK 客户端的进程）；CLI、TUI 与内嵌 WebUI 都是它的前端，通过本机回环 HTTP 与事件流协作。协议与进程模型见 [docs/daemon.md](docs/daemon.md)。

**状态：`0.6.0-pre.1` 预发布；最近一次正式发布是 `0.5.4`。** 0.6.0 把 daemon 变成唯一打开 SDK 客户端的进程，CLI / TUI / 矩阵全部改走本机 HTTP + SSE，详见 [docs/daemon.md](docs/daemon.md)。0.5 为破坏性架构重写，迁移与设计记录见 [docs/0.5.0-rust-core.md](docs/0.5.0-rust-core.md) 和 SDK 的 `docs/rewrite-0.5.md`。

## 特性

* **多源聚合下载**：经由 NodeStoneSDK 的魔改 libtorrent，同一文件同时从 Mojang 官方源与 BMCLAPI 等镜像 WebSeed 并发拉取。
* **BitTorrent v2 做种**：把已下载的版本目录直接作为 v2 种子做种，向 DHT / PEX / tracker 宣告，成为生态里的 seeder；fastresume 带文件指纹校验。
* **单一 daemon，多前端**：`download` / `seed` / `matrix` / `tui` 等命令没有 daemon 时会自动拉起一个跟随当前进程生命周期的临时 daemon，结束后空闲退出；`nodestone daemon` 是常驻实例。事件（任务进度、做种状态、统计）经 SSE 推送，内嵌 WebUI 提供 Dashboard / Torrents / Tasks / Settings / Auto-seed / Events。
* **清单自动更新与 auto-seed**：daemon 周期性刷新配置的 provider 清单（Minisign 验签），并按预设（命名空间、正式版版本号、总量上限）自动下载并做种最新版本。默认使用 Compass 官方的四个命名空间 `minecraft`、`modloader_fabric`、`modloader_forge`、`modloader_neoforge`，一个客户端同时服务原版与 Fabric / Forge / NeoForge 的加载器文件；`--provider-config` 可换成自定义子集或镜像。见 [docs/providers.md](docs/providers.md) 与 [docs/daemon.md](docs/daemon.md)。
* **做种集只存在于运行期**：daemon 启动时不会自动恢复上一次会话的做种集；只有被明确要求的种子（启动参数 `--seed`/`--auto-seed`、`seed` 命令、WebUI 或 auto-seed 规则）才开始做种。`state.json` 不再是做种集的来源。
* **轻量、可移植的核心**：本仓直接依赖 SDK 的 `nodestone-core`，不经过 C ABI；CLI 只是命令行前端，daemon 与 WebUI 都在 `nodestone-cli` 一个二进制里。
* **吞吐矩阵**：内置 `nodestone matrix` 基准（自 Tongstone 移植），对比 plain HTTP 与 NodeStoneSDK 多源引擎在不同并发度 / 源过滤下的吞吐，见 [docs/matrix.md](docs/matrix.md)。

## 工作区结构

```
crates/
├── nodestone-matrix # 吞吐矩阵基准：plain / ns 引擎、抽样、报告（`nodestone matrix`）
└── nodestone-cli    # clap 命令行前端、daemon（任务/做种/catalog/设置）、TUI 与内嵌 WebUI
```

`Cargo.toml` 的 `nodestone-core` 固定到 SDK 提交 `61afa39`，并与 `.github/native-tag` 同步。SDK 的 core 与引擎构建参数在 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 仓库的 `docs/` 中维护。

## 构建

需要 Rust ≥ 1.89、CMake/Ninja、C++17 工具链，以及用 SDK 的 `scripts/fetch-libtorrent.sh` 构建、按级别 2 裁剪并写入 trim stamp 的共享 libtorrent 2.x（连同 Boost、OpenSSL、SQLite、zlib）。客户端的 CI 与发布工作流已包含三平台完整命令，见 `.github/workflows/ci.yml`、`.github/workflows/release.yml`。

```bash
# 1. 准备固定版本的 NodeStoneSDK 源码与 libtorrent（这里以 Linux 为例）
git clone https://github.com/NodeStoneDev/NodeStoneSDK
git -C NodeStoneSDK checkout 61afa39c22db7d2a525e4d7ba4c1fe7f994788f0
bash NodeStoneSDK/scripts/fetch-libtorrent.sh /tmp/libtorrent-ns
LT_TRIM_CMAKE=($(bash NodeStoneSDK/scripts/libtorrent-trim.sh cmake-args 2))
cmake -S /tmp/libtorrent-ns -B /tmp/libtorrent-build -G Ninja \
  -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/tmp/lt-install \
  -DCMAKE_INSTALL_LIBDIR=lib -DBUILD_SHARED_LIBS=ON \
  -Dwebtorrent=OFF -Dbuild_tests=OFF -Dbuild_examples=OFF -Dbuild_tools=OFF -Dpython-bindings=OFF \
  ${LT_TRIM_CMAKE[@]}
cmake --build /tmp/libtorrent-build && cmake --install /tmp/libtorrent-build
bash NodeStoneSDK/scripts/libtorrent-trim.sh stamp /tmp/lt-install 2

# 2. 构建与测试客户端
export NODESTONE_LIBTORRENT_PREFIX=/tmp/lt-install
export RUSTFLAGS="-L native=/tmp/lt-install/lib -C link-arg=-Wl,-rpath,/tmp/lt-install/lib"
cargo build --release
cargo test --workspace
```

* 环境变量：`NODESTONE_LIBTORRENT_PREFIX` 必填；`NODESTONE_BOOST_PREFIX`、`NODESTONE_OPENSSL_PREFIX` 在 Boost/OpenSSL 头文件或库不在默认搜索路径时需要；`CXX` 可指定 C++ 编译器。
* **Linux**：用系统 C 链接器即可；发布包要求 glibc ≥ 2.35。本地构建/测试时 `RUSTFLAGS` 的 rpath 用于找到 libtorrent；发布包会把 libtorrent 等非系统运行时闭包放在 `nodestone` 旁。
* **macOS**：需要 Xcode Command Line Tools；发布包为 arm64（macOS 15 构建，ad-hoc 签名、未公证），包内 dylib 闭包与可执行文件同目录，通过 `@executable_path` 解析。
* **Windows**：使用 MSYS2 UCRT64 的 `gcc` 与 `x86_64-pc-windows-gnu` Rust 工具链；引擎构建脚本会把 libtorrent、OpenSSL 与 MinGW 运行时 DLL 复制到目标产物旁。示例：`export NODESTONE_LIBTORRENT_PREFIX=C:/path/to/lt-install; export NODESTONE_BOOST_PREFIX=C:/msys64/ucrt64; export NODESTONE_OPENSSL_PREFIX=C:/msys64/ucrt64`。
* 依赖的 SDK 由 Cargo 按固定提交拉取；`.github/native-tag`（当前 `61afa39`）与 `Cargo.toml`/`Cargo.lock` 必须保持一致。开发时也可以 `workflow_dispatch` 的 `sdk_ref` 临时指定同一提交。

### 发布包内容（0.6.0-pre.1 预发布沿用 0.5.4 的包结构）

* `nodestone-<版本>-windows-x64.zip`：`nodestone.exe` + 非系统 DLL 闭包（libtorrent、OpenSSL、MinGW 运行时等）+ `README.txt`、`VERSION`、`LICENSE`、`LICENSE-ip2region.md`。
* `nodestone-<版本>-linux-x64.tar.gz`：`nodestone` + 非系统 `.so` 闭包（libtorrent 等；glibc 等系统库不打入）+ 同上文本文件；二进制带 `$ORIGIN` rpath。
* `nodestone-<版本>-linux-arm64.tar.gz`：同上，原生 aarch64 构建，glibc ≥ 2.35。
* `nodestone-<版本>-macos-arm64.tar.gz`：`nodestone` + 非系统 dylib 闭包（重写为 `@executable_path`）+ 同上文本文件；仅 arm64，未发布 macOS x86_64 包。

每个归档附对应的 `.sha256`。归档内附带 `nodestone --help` / `version` 冒烟；运行时不需要 `LD_LIBRARY_PATH` 或 `DYLD_LIBRARY_PATH`。

## 使用

```bash
nodestone version                       # SDK / NCP / libtorrent 版本与目录
nodestone manifest                      # 拉取并验签清单，打印 revision 与种子数
nodestone list                          # 列出清单里的种子
nodestone list --filter 1.0 --json      # 过滤 / JSON 输出
nodestone list --namespace modloader_fabric  # 只看某个命名空间的种子

nodestone download minecraft-1.0-full              # 下载某版本全部文件
nodestone download minecraft-1.0-full --meta-only  # 只解析元数据
nodestone download minecraft-1.0-full --report dl.json
nodestone download minecraft-1.0-full --log         # 临时开启本次诊断日志
nodestone download minecraft-1.0-full --peers off --web-seeds on

nodestone log on                                     # 持久开启日志（默认关闭）
nodestone log off
nodestone log inspect <FILE> [--json]                # 离线查看、汇总诊断日志

nodestone seed minecraft-1.0-full          # 加入常驻 daemon 的做种集并确认（卡住则默认 120s 超时退出）
nodestone seed minecraft-1.0-full --watch  # 确认后继续打印做种状态

nodestone status                        # 查看运行中 daemon 的做种集与实时状态（--json 机器可读）
nodestone remove minecraft-1.0-full     # 从做种集中移除（unenroll）

# 种子名：原版 Minecraft 现役是 minecraft-<版本>-release（如 minecraft-26.4-release），
# 旧的 -full 名字（如 minecraft-1.0-full）仍然可用；modloader 名称形如
# <loader>-<mc 版本>-<loader 版本>，如 fabric-1.21.4-0.20.1、neoforge-26.3-26.3.0.122。

nodestone daemon                        # 前台常驻（调试入口，不被空闲退出）
nodestone daemon start                  # 后台常驻并等到就绪（打印 pid / port / WebUI 地址）
nodestone daemon status [--json]        # 是否运行、pid、端口、做种数、活动任务
nodestone daemon reload                 # 重读 settings.json 并热应用
nodestone daemon restart                # 重启（应用需重启的项：目录、代理、provider 等）
nodestone daemon stop

# 常驻 daemon 的启动参数（本次进程的规格，不写回 settings.json）
nodestone daemon start --seed minecraft-1.0-full --auto-seed default --refresh-interval 300
nodestone daemon start --seed all       # 做种清单里所有 torrent（全量 seeder）

# 交互式终端界面（nvim 风格：TREE / DETAIL 双栏、模式状态行、补全菜单）
nodestone tui                                  # 别名：nodestone ui
# 下载时主区域底部显示速度曲线：1 秒一个柱，标题显示当前/峰值/平均速率
# TUI 界面预览：docs/screenshots/tui-main.png、tui-completion.png、tui-help.png、tui-filter.png
# 在 shell 中启用动态补全（候选来自当前 CLI 与本地清单缓存）
nodestone completion                          # 打印各 shell 的一次性启用命令
nodestone completion bash                     # 只打印 bash 的启用行
source <(COMPLETE=bash nodestone)             # bash 示例，之后 Tab 补全版本名

# 吞吐矩阵（从 Tongstone 工具移植，见 docs/matrix.md）
nodestone matrix info
nodestone matrix list
nodestone matrix files minecraft-1.0-full --limit 10
nodestone matrix run minecraft-1.0-full --engine plain --sources origin --max-files 20 --timeout 300
nodestone matrix run minecraft-1.0-full --engine ns --sources both --stall-timeout -1 --dry-run
nodestone matrix run minecraft-1.0-full --engine ns --peers off --web-seeds on --log
```

全局选项：`--cache-dir`、`--download-dir`、`--state-file`、`--provider-config <FILE>`（或 `NODESTONE_PROVIDER_CONFIG`）、`--tracker <URL>`（可重复，追加到每个种子）、`-q/--quiet`。

provider 配置：默认使用 Compass 官方的四个命名空间（`minecraft`、`modloader_fabric`、`modloader_forge`、`modloader_neoforge`）；`--provider-config` 可换成自定义子集或镜像，文件格式、默认值、校验规则与示例见 [docs/providers.md](docs/providers.md)。不传该选项时若数据目录下存在 `providers.json` 会自动读取。

数据目录默认：Windows 为 `%LOCALAPPDATA%\NodeStone`，Unix 为 `$XDG_DATA_HOME/nodestone` 或 `~/.local/share/nodestone`；可用 `NODESTONE_DATA_DIR` 覆盖。内含 `cache/`、`downloads/`、`settings.json`、`catalog.json`、`logs/` 和 `run/`（`daemon.json` 记录运行中 daemon 的 pid、端口与 token；`daemon.lock` 保证单实例）。`state.json` 仅作为 `session_state_path` 的命名来源保留，不再存储做种集。`matrix` 另接受 `--work-dir`（环境变量 `NODESTONE_MATRIX_WORK`，默认 `nodestone-matrix-work`）和 `--json`；`--stall-timeout` 为 0 使用 SDK 默认 30 秒，负值禁用，正值表示秒数。完整选项与超时语义见 [docs/matrix.md](docs/matrix.md)。

### 下载控制与诊断日志

`download` 与 `matrix run` 都支持 `--peers on|off`、`--web-seeds on|off` 和 `--web-seed-connections N`（矩阵为每 cell 的并发级别）。peer 仅指 BitTorrent 普通 peer，web seed 指 torrent 的 HTTP 源与 NS 镜像源；两者可独立关闭并保留源列表，重新开启会重新连接。`matrix` 在 `--web-seeds off` 时不运行 plain HTTP cell；两个开关都关闭时 matrix 报用法错误。SDK 默认并发为 64。

诊断日志默认关闭，开启后每个 `download` / `matrix run` 调用生成一个 gzip NDJSON 文件（`.nslog.gz`）。`--log` 不指定文件时写入 `<data-dir>/logs/`，并打印实际路径；`--log=FILE` 写入指定文件。持久开关只影响之后的 `download` / `matrix` 运行，由 `nodestone log on|off` 修改，设置保存在 `<data-dir>/settings.json`。日志只留在本机，不上传、不轮转、不限长度；关闭时不启用采样、不加载 GeoIP、不写额外文件。用户排查时直接提交生成的日志文件即可。

日志包含运行参数与生效配置、时间事件、每 50ms 一次总进度、每 100ms 一次引擎明细（每个 peer、web seed、NS scheduler 组/lane 的累计字节、速率、连接与状态，以及 libtorrent 的 session stats 和事件），直接 HTTP 请求的起止、每跳重定向/响应与状态重试事件，以及文件校验和错误。GeoIP 经 `ip2region` 的离线 CN 库匹配国内公网 IP 的省份、城市与运营商；IP 原样记录、不哈希，境外/私网/保留地址不附加 GeoIP。URL 会去掉凭据、查询串和片段。下载速度曲线由总量采样（`bytes_done` 的增量除以时间差）按 1 秒分桶取峰值得到，记录的 `speed_curves` 写入日志 footer；超过 600 个桶时自动合并相邻桶并加倍桶宽。`nodestone log inspect` 会按任务/矩阵 cell 打印曲线文本（`speed curve <key>`）与柱状图，`--json` 中位于 `speed_curves` 字段。非 `--quiet` 的 `download` 结束时也会在 stderr 打印一行曲线。

日志格式和读取限制见 [docs/matrix.md](docs/matrix.md) 与 `nodestone log inspect`。

## 做种与 daemon 的工作方式

1. 每个数据目录只有一个 daemon 打开 SDK 的 `Client`（唯一的 libtorrent session）。`download`/`seed`/`matrix`/`tui` 发现没有 daemon 时会自动拉起一个临时实例，命令结束后若没有客户端连接、没有运行中任务、没有做种，宽限期（10 秒）后退出；`nodestone daemon` / `daemon start` 是常驻实例，不参与空闲退出。
2. `seed` 通过 `seed.add` 把目标加入运行期的做种集：本地文件已就绪（`plan_seed` 完整）就立即 `seed_torrent(torrent_file, content_path=download_dir)` 并等待哈希校验完成；缺文件则先提交 `download` 任务，完成后自动做种。种子之间共用 `download_dir`，按各自内部相对路径落盘。
3. 做种集不持久化：daemon 重启后不会自动恢复上次的做种。要恢复用 `daemon start --seed <名称>`（或 `--seed all`）、`seed` 命令，或 `settings.json` 里的 auto-seed 预设。被 `remove` 的种子在当前进程内不再被 auto-seed 加回。
4. 常驻 daemon 周期性刷新清单（`--refresh-interval`，默认 300 秒）并按 `auto_seed` 预设评估：在预设命名空间（按条目的 `namespace` 字段归属）里取正式版（`stable_only`）按版本号从新到旧累加实际体积（`max_total_bytes` 上限）入窗，新入窗且本地缺文件的按 `auto_download` 自动下载后做种；被挤出窗口的 auto-seed 种子停止做种，`auto_delete` 为真时才按 catalog entry 的 `files` 列表逐个删除由 auto-seed 自己下载的文件（并把因此变空的目录清掉），保留手动 `seed` 的条目。预设的字段、选择规则与轮换细节见 [docs/daemon.md](docs/daemon.md)。
5. 热设置（上传/下载限速、并发、peer/web-seed/tracker 开关、DHT/LSD、日志开关、auto-seed 预设）可由 `settings.json` + `daemon reload`、CLI 或 WebUI 修改并即时生效；目录、代理、provider、tracker、监听端口需要 `daemon restart`。

### 内嵌 WebUI

`daemon start` / `daemon status` 会打印形如 `http://127.0.0.1:<port>/?token=<token>` 的地址（token 也在 `<data-dir>/run/daemon.json` 里）。WebUI 由二进制内嵌，只绑回环，无账号体系；页面：Dashboard（速率、流量、额度、活动任务、近一小时统计图）、Torrents（清单、做种集、catalog，可下载/做种/暂停/恢复/移除）、Tasks（任务列表、进度、取消、结果）、Settings（热生效项编辑 + 只读的 daemon 段）、Auto-seed（预设编辑、激活、立即评估）、Events（SSE 事件流）。API 细节（`POST /api/rpc`、`GET /api/snapshot`、`GET /api/events`）见 [docs/daemon.md](docs/daemon.md)。

## 已知限制（0.6.0-pre.1）

* 磁力链接投递暂不支持；仅有磁力链接的种子返回明确错误。
* daemon 内下载、做种与 auto-seed 都经过同一个 SDK session 串行执行（`client_gate`）：并发提交的下载任务会排队，前一个下载结束才轮到下一个，其间任务状态为 `queued`/`running` 但进度不动。
* HTTP 层会对瞬时传输错误与 429/502/503/504 自动重试 2 次（指数退避，尊重 `Retry-After`，等待封顶 10 秒）；过期直链的 401/403/404/410 会触发一次清单刷新后重试。清单、签名与证书错误不重试。
* C ABI 版本为 0（库名 `nodestone`，JSON 协议）；ABI 0 内保持兼容，不兼容变更会提升 ABI 版本并同步 Java/.NET 绑定。
* 未发布 macOS x86_64 客户端包；macOS arm64 本地签名、未走 Apple 公证。Windows 仅提供 x64 包。
* Linux 包要求 glibc ≥ 2.35；Windows 使用 MinGW UCRT64 工具链，产物不依赖 MSVCRT 运行库。
* 诊断日志只记录客户端可见的事件与采样：直链 HTTP 的 hop、重定向、响应和重试会被记录，但不记录 DNS/TCP/TLS 握手细节；libtorrent 内部事件通过其 alert 队列采集，`piece_finished` 等事件取决于 libtorrent 自身的告警设置。

## 验证范围（2027-01-02，0.6.0-pre.1）

* 0.6.0 daemon 架构（`0.6.0-pre.1` 预发布）：daemon 成为唯一打开 SDK 客户端的进程，CLI/TUI/矩阵全部改走本机 HTTP + SSE；新增任务引擎、做种集、settings 热生效、catalog、auto-seed 预设与轮换、内嵌 WebUI。本机通过：`cargo fmt --all -- --check`、`cargo clippy --offline --workspace --all-targets -- -D warnings`（无警告）、`cargo test --workspace --offline`（CLI 51 单测 + 12 集成 daemon_e2e + 2 集成 download_logging、diagnostics 14、matrix 20 单测 + 集成 14 + 日志 1 + 超时 2，共 116 项全绿）。daemon 集成测试真起 daemon 子进程 + 本地 HTTP provider + 本地签名清单，覆盖 direct_file 下载与 shutdown、`task.cancel` 与前端断开取消、重复提交合并、两个并发下载共享同一 torrent 时都完成、下载期间挂起并恢复重叠种子、torrent 经 `web_seed_mirrors` 下载并做种与 `seed.remove`/未知名字 `not_found`、ephemeral 空闲退出、auto-seed 跨 revision 轮换并自动删文件、401 鉴权。手工冒烟：临时数据目录 `daemon start` → `daemon status` → WebUI `GET /?token=…` 返回页面、错误 token 401 → `daemon stop`。三平台 CI（Linux/Windows/macOS）已在提交 4b57ead 上全绿（40c8cc6 与文档提交已推送，CI 在文档提交上复验）；真实网络结果见下一条，多节点（Linux）与跨公网回归仍未跑。
* 本地真实网络验证（2027-01-02，0.6.0-pre.1，compass.nodest.one 的 `v012`/`minecraft` 命名空间，清单 revision 14→17）：`daemon start --seed minecraft-1.0-release` → 下载 487 文件 51.3 MiB 0 失败并做种；`download minecraft-26.2-release` / `26.3-release` / `26.4-release` 单任务各 0 失败（5194 / 5267 / 5525 文件）；三者并发提交同样 0 失败；auto-seed 预设（`max_total_bytes` 2 GiB、`stable_only`、`auto_download`）在真实清单上一轮把 26.2/26.3/26.4 全部下载并 `finished`，0 失败。WebUI `GET /?token=…` 200、错误 token 的 `/api/snapshot` 401，长下载期间快照响应约 0.1 秒。重叠种子路径复验：先 `seed minecraft-26.3-release`（finished）再 `download minecraft-26.4-release` → 任务 done、ok=5525、failed=0，任务 lines 显示 `resumed seed minecraft-26.3-release`，结束后种子集仍有 26.3 且 source 仍为 `seed`（修复前该路径实测 8 文件失败）。
* 0.5.4 新增下载速度曲线：TUI 下载时在主区域底部显示 `SPEED` 面板（当前/峰值/平均速率），日志 footer 记录 `speed_curves` 供 `log inspect` 查看（JSON 与柱状图），非 `--quiet` 下载结束在 stderr 输出一行曲线；短下载也会在结束时记录最终 totals 快照，保证日志曲线不缺失。本机 `cargo test --workspace --locked` 全量通过（CLI 38 单测 + 2 集成、diagnostics 14、matrix 18 单测 + 14 集成 + 日志 1 + 超时 2），fmt 与 clippy `-D warnings` 通过。
* SDK 0.5.2 已发布 `native-v0.5.2`；新增下载限速与 peer/web-seed 开关（默认 WebSeed 连接数 64）、完整诊断事件与快照接口。Client 0.5.2 使用同一 tag。
* 本机测试（2026-12-26）覆盖诊断日志 crate、CLI 端到端（直链下载、持久开关、显式日志与关闭行为）、matrix plain 引擎日志、SDK 引擎事件/限速测试与 C ABI 测试：Client 全量 71 项测试通过（CLI 29、下载日志端到端 2、diagnostics 6、matrix 单测 18、matrix 集成 14、timeout 2）；SDK engine 18 项、core 与 C ABI 全部套件通过。CI 使用 Linux/Windows/macOS 构建后复验。
* 本机测试（2026-12-29）覆盖新增的 TUI 与 shell 动态补全：`cargo test --workspace --locked --offline` 全量通过（CLI 37 单测 + 2 集成、diagnostics 6、matrix 单测 18 + 集成 14 + 日志 1 + 超时 2）；TUI 在 xvfb 虚拟显示器上的真实 `konsole` 终端内截图验证（主视图、补全菜单、帮助、过滤，见 `docs/screenshots/`）；三平台 CI 通过。
* 历史真实网络数据（0.5.1）：三节点 `minecraft-26.2-full` 测试中 NS-128 最好成绩在 Windows 本机 / lan150 / ali121 分别为 43.97 / 59.78 / 22.05 MiB/s，plain-128 分别为 27.90 / 29.29 / 20.59 MiB/s；两引擎均为 5194/5194 文件、0 失败。该项不包含 0.5.2 新功能的真实网络复测。
* 真实网络与干净安装检查项见 SDK 的 `docs/real-network-acceptance.md`；尚未完成的跨平台/公网项不视为已验证。

### 历史记录（2026-12-22，0.5.0）

* SDK 0.5.0 已发布 native-v0.5.0；0.5.0-pre.4 至 0.5.0 的修复补齐了批处理并发与 `fail_fast`、`set_options`、网络计费自动探测、代理/TLS、直链刷新、做种停止、磁力元数据导出、Windows arm64 与裁剪自检等能力。Client 0.5.0 使用同一 tag，并在 Linux/Windows/macOS CI 上复验构建与测试。
* 真实网络下载与做种验收记录仍是 2026-12-19 的 `minecraft-1.0-full` 单机结果；发布前真实网络与干净安装检查项见 SDK 的 `docs/real-network-acceptance.md`，尚未完成的跨平台/公网项不视为已验证。

### 历史记录（2026-12-19，0.5.0-pre.1）

* Rust core 与引擎离线测试、C ABI 测试（11 项）、Java/.NET smoke 已在 SDK 0.5.0-pre.1 的三平台 CI 及本地验证；客户端 workspace 33 项测试（CLI 10、matrix 单元 8、集成 13、超时 2）在本机通过，并由 Linux/Windows/macOS 的 Client CI 复验。
* 真实网络下载：完整 Minecraft `minecraft-1.0-full` 清单 487 个文件、53,782,490 字节，逐项失败 0；同一 core/引擎做种进程完成后，在仅允许 loopback peer 的过滤条件下由第二个客户端重新取回全部字节，seeder 的读取计数精确增加 53,782,490 字节（证明来自本地做种而非 WebSeed）。
* 做种进程连续运行 30 分钟（02:35:16–03:05:16 +08:00）无崩溃，结束时约 27 MB 工作集、12 线程、303 句柄；stop 后正常退出。
* 尚未完成：跨公网节点/代理的真实网络回归、Linux/macOS 真实网络下载、与 0.4 `plain`/`ns` 的性能对比、Java/.NET 发布包在真实网络下的验收。不要把离线/单机结果当作这些路径的保证。

## CI / 发布

* `.github/native-tag`：配套 NodeStoneSDK 提交，内容为 `61afa39c22db7d2a525e4d7ba4c1fe7f994788f0`；`ci.yml`、`platform-tests.yml` 与 `release.yml` 的 SDK checkout 默认都用它；`Cargo.toml` 的 `nodestone-core` git rev 与 `Cargo.lock` 保持一致。下一次发布 SDK native tag 后再切换回 tag。
* `.github/workflows/ci.yml`：每次 push/PR 在 Linux x86_64（ubuntu-22.04）、Windows x86_64（UCRT64）、macOS arm64（macos-15）上从源码构建固定版本 libtorrent，运行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `cargo test --workspace --locked`。CI 不访问外部网络、不跑发布门。
* `.github/workflows/platform-tests.yml`：仅手动触发，可选 `linux-arm64` / `macos-arm64` / `macos-x86_64` / `all`，执行同样的构建、lint 与测试；用于验证未纳入日常 CI 的架构。
* `.github/workflows/release.yml`：推送 `v*` tag 时构建并发布四份 CLI 归档（见上）；`workflow_dispatch` 不填 `release_tag` 时只做构建与运行冒烟（dry-run），不创建 release。各 job 对同一 GitHub Release 并发安全地 `gh release view || gh release create --prerelease` 后 `gh release upload --clobber` 自己的归档与 `.sha256`。
* 原生层（Rust core、引擎 shim、C ABI、Java/.NET 绑定与 SDK 发布资产）由 NodeStoneSDK 的 `ci.yml` / `native-release.yml` 验证并发布；客户端只 pin 对齐版本并发布自己的 CLI 包。

0.4.x 的旧版 `sdk-upgrade.md` 保留为历史迁移记录（其中预构建原生包流程已不适用于 0.5）；版本切换以 `.github/native-tag`、`Cargo.toml` 与 SDK docs 为准。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。诊断日志嵌入的 ip2region CN 数据按 Apache-2.0 或 MIT 许可使用，许可全文见 `crates/nodestone-diagnostics/data/LICENSE-ip2region.md`，发布归档中同时附带 `LICENSE-ip2region.md`。
