# NodeStoneClient

NodeStone 生态的 Minecraft Java 版下载 / 做种客户端。0.5 起直接依赖 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 的 Rust 核心 `nodestone-core`（底层只保留一层很薄的 C++ 引擎 shim 对接魔改 libtorrent 2.1.3，按 NCP v0.12 用清单里的 `web_seed_mirrors` 做多源聚合 WebSeed），CLI、daemon 与吞吐矩阵都是原生 Rust。

功能定位：**下载 Minecraft → 持续做种 → 作为 seeder 参与 BitTorrent v2 / DHT / PEX → 自动跟随清单更新并做种最新版本**。先交付 CLI，`daemon` 常驻进程为后续 Desktop / WebUI 复用同一核心。

**状态：`0.5.4` 正式发布。** 0.5 为破坏性架构重写，迁移与设计记录见 [docs/0.5.0-rust-core.md](docs/0.5.0-rust-core.md) 和 SDK 的 `docs/rewrite-0.5.md`。

## 特性

* **多源聚合下载**：经由 NodeStoneSDK 的魔改 libtorrent，同一文件同时从 Mojang 官方源与 BMCLAPI 等镜像 WebSeed 并发拉取。
* **BitTorrent v2 做种**：把已下载的版本目录直接作为 v2 种子做种，向 DHT / PEX / tracker 宣告，成为生态里的 seeder；fastresume 带文件指纹校验。
* **清单自动更新**：`daemon` 周期性刷新配置的 provider 清单（Minisign 验签），发现新版本自动下载并加入做种集。默认使用 Compass 官方的四个命名空间：`minecraft`、`modloader_fabric`、`modloader_forge`、`modloader_neoforge`，一个客户端同时服务原版与 Fabric / Forge / NeoForge 的加载器文件；`--provider-config` 可换成自定义子集或镜像，见 [docs/providers.md](docs/providers.md)。
* **崩溃/重启可恢复**：SDK 不跨会话保留种子，客户端自己把做种集持久化到 `state.json`，daemon 启动时重新挂载；清单缓存与每日上传预算落在 SQLite 缓存。
* **轻量、可移植的核心**：本仓直接依赖 SDK 的 `nodestone-core`，不经过 C ABI；CLI 只是命令行前端与 daemon，后续可被 Desktop / WebUI 直接依赖。
* **吞吐矩阵**：内置 `nodestone matrix` 基准（自 Tongstone 移植），对比 plain HTTP 与 NodeStoneSDK 多源引擎在不同并发度 / 源过滤下的吞吐，见 [docs/matrix.md](docs/matrix.md)。

## 工作区结构

```
crates/
├── nodestone-matrix # 吞吐矩阵基准：plain / ns 引擎、抽样、报告（`nodestone matrix`）
└── nodestone-cli    # clap 命令行前端、daemon 与状态持久化
```

`Cargo.toml` 的 `nodestone-core` 固定到 SDK 提交 `19bf278`，并与 `.github/native-tag` 同步。SDK 的 core 与引擎构建参数在 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 仓库的 `docs/` 中维护。

## 构建

需要 Rust ≥ 1.89、CMake/Ninja、C++17 工具链，以及用 SDK 的 `scripts/fetch-libtorrent.sh` 构建、按级别 2 裁剪并写入 trim stamp 的共享 libtorrent 2.x（连同 Boost、OpenSSL、SQLite、zlib）。客户端的 CI 与发布工作流已包含三平台完整命令，见 `.github/workflows/ci.yml`、`.github/workflows/release.yml`。

```bash
# 1. 准备固定版本的 NodeStoneSDK 源码与 libtorrent（这里以 Linux 为例）
git clone https://github.com/NodeStoneDev/NodeStoneSDK
git -C NodeStoneSDK checkout 19bf2786733c27db8c3433ad1b0cb37981f19ef3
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
* 依赖的 SDK 由 Cargo 按固定提交拉取；`.github/native-tag`（当前 `19bf278`）与 `Cargo.toml`/`Cargo.lock` 必须保持一致。开发时也可以 `workflow_dispatch` 的 `sdk_ref` 临时指定同一提交。

### 发布包内容（0.5.4）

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

nodestone seed minecraft-1.0-full          # 做种并确认（卡住则默认 120s 超时退出）
nodestone seed minecraft-1.0-full --watch  # 常驻做种

nodestone status                        # 查看已登记种子的状态
nodestone remove minecraft-1.0-full     # 从做种集中移除（unenroll）

nodestone daemon                        # 常驻：自动更新清单 + 下载 + 做种最新版本
nodestone daemon --once                 # 只跑一轮（测试 / cron）
nodestone daemon --all                  # 做种清单里所有 torrent（全量 seeder）
nodestone daemon --all --no-download    # 只做种本地已有的文件
nodestone daemon --name minecraft-1.0-full --refresh-interval 300 --no-download
nodestone daemon --namespace modloader_fabric --all   # 做种该命名空间全部种子（modloader 种子没有 *-full，需 --name 或 --all）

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

数据目录默认：Windows 为 `%LOCALAPPDATA%\NodeStone`，Unix 为 `$XDG_DATA_HOME/nodestone` 或 `~/.local/share/nodestone`；可用 `NODESTONE_DATA_DIR` 覆盖。内含 `cache/`、`downloads/`、`state.json`、`settings.json` 和 `logs/`。`matrix` 另接受 `--work-dir`（环境变量 `NODESTONE_MATRIX_WORK`，默认 `nodestone-matrix-work`）和 `--json`；`--stall-timeout` 为 0 使用 SDK 默认 30 秒，负值禁用，正值表示秒数。完整选项与超时语义见 [docs/matrix.md](docs/matrix.md)。

### 下载控制与诊断日志

`download` 与 `matrix run` 都支持 `--peers on|off`、`--web-seeds on|off` 和 `--web-seed-connections N`（矩阵为每 cell 的并发级别）。peer 仅指 BitTorrent 普通 peer，web seed 指 torrent 的 HTTP 源与 NS 镜像源；两者可独立关闭并保留源列表，重新开启会重新连接。`matrix` 在 `--web-seeds off` 时不运行 plain HTTP cell；两个开关都关闭时 matrix 报用法错误。SDK 默认并发为 64。

诊断日志默认关闭，开启后每个 `download` / `matrix run` 调用生成一个 gzip NDJSON 文件（`.nslog.gz`）。`--log` 不指定文件时写入 `<data-dir>/logs/`，并打印实际路径；`--log=FILE` 写入指定文件。持久开关只影响之后的 `download` / `matrix` 运行，由 `nodestone log on|off` 修改，设置保存在 `<data-dir>/settings.json`。日志只留在本机，不上传、不轮转、不限长度；关闭时不启用采样、不加载 GeoIP、不写额外文件。用户排查时直接提交生成的日志文件即可。

日志包含运行参数与生效配置、时间事件、每 50ms 一次总进度、每 100ms 一次引擎明细（每个 peer、web seed、NS scheduler 组/lane 的累计字节、速率、连接与状态，以及 libtorrent 的 session stats 和事件），直接 HTTP 请求的起止、每跳重定向/响应与状态重试事件，以及文件校验和错误。GeoIP 经 `ip2region` 的离线 CN 库匹配国内公网 IP 的省份、城市与运营商；IP 原样记录、不哈希，境外/私网/保留地址不附加 GeoIP。URL 会去掉凭据、查询串和片段。下载速度曲线由总量采样（`bytes_done` 的增量除以时间差）按 1 秒分桶取峰值得到，记录的 `speed_curves` 写入日志 footer；超过 600 个桶时自动合并相邻桶并加倍桶宽。`nodestone log inspect` 会按任务/矩阵 cell 打印曲线文本（`speed curve <key>`）与柱状图，`--json` 中位于 `speed_curves` 字段。非 `--quiet` 的 `download` 结束时也会在 stderr 打印一行曲线。

日志格式和读取限制见 [docs/matrix.md](docs/matrix.md) 与 `nodestone log inspect`。

## 做种与 daemon 的工作方式

1. `seed`/`daemon` 先 `get_torrent` 把版本的文件树展开；做种内容是 `download_dir` 下的版本目录。
2. `seed_torrent(torrent_file, content_path=download_dir, ...)` 挂载种子；引擎先做真实哈希校验（或带指纹的 fastresume）后进入 seeding。
3. daemon 把做种集写入 `state.json`；每次启动读回并对每个 enabled 种子重新 `seed_torrent`（SDK 不跨会话保留），再循环 `service_seed`。
4. 每轮 `refresh_manifest`，若清单 revision 变化就重新挑选目标（默认最新的 `*-full`）下载并加入做种。加 `--all` 则做种清单中所有 torrent；只有 raw-file/integrated 交付、缺少 torrent 元数据的条目会被跳过。

## 已知限制（0.5.4）

* 磁力链接投递暂不支持；仅有磁力链接的种子返回明确错误。
* HTTP 层会对瞬时传输错误与 429/502/503/504 自动重试 2 次（指数退避，尊重 `Retry-After`，等待封顶 10 秒）；过期直链的 401/403/404/410 会触发一次清单刷新后重试。清单、签名与证书错误不重试。
* C ABI 版本为 0（库名 `nodestone`，JSON 协议）；ABI 0 内保持兼容，不兼容变更会提升 ABI 版本并同步 Java/.NET 绑定。
* 未发布 macOS x86_64 客户端包；macOS arm64 本地签名、未走 Apple 公证。Windows 仅提供 x64 包。
* Linux 包要求 glibc ≥ 2.35；Windows 使用 MinGW UCRT64 工具链，产物不依赖 MSVCRT 运行库。
* 诊断日志只记录客户端可见的事件与采样：直链 HTTP 的 hop、重定向、响应和重试会被记录，但不记录 DNS/TCP/TLS 握手细节；libtorrent 内部事件通过其 alert 队列采集，`piece_finished` 等事件取决于 libtorrent 自身的告警设置。

## 验证范围（2026-12-30，0.5.4）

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

* `.github/native-tag`：配套 NodeStoneSDK 提交，内容为 `19bf2786733c27db8c3433ad1b0cb37981f19ef3`；`ci.yml`、`platform-tests.yml` 与 `release.yml` 的 SDK checkout 默认都用它；`Cargo.toml` 的 `nodestone-core` git rev 与 `Cargo.lock` 保持一致。下一次发布 SDK native tag 后再切换回 tag。
* `.github/workflows/ci.yml`：每次 push/PR 在 Linux x86_64（ubuntu-22.04）、Windows x86_64（UCRT64）、macOS arm64（macos-15）上从源码构建固定版本 libtorrent，运行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `cargo test --workspace --locked`。CI 不访问外部网络、不跑发布门。
* `.github/workflows/platform-tests.yml`：仅手动触发，可选 `linux-arm64` / `macos-arm64` / `macos-x86_64` / `all`，执行同样的构建、lint 与测试；用于验证未纳入日常 CI 的架构。
* `.github/workflows/release.yml`：推送 `v*` tag 时构建并发布四份 CLI 归档（见上）；`workflow_dispatch` 不填 `release_tag` 时只做构建与运行冒烟（dry-run），不创建 release。各 job 对同一 GitHub Release 并发安全地 `gh release view || gh release create --prerelease` 后 `gh release upload --clobber` 自己的归档与 `.sha256`。
* 原生层（Rust core、引擎 shim、C ABI、Java/.NET 绑定与 SDK 发布资产）由 NodeStoneSDK 的 `ci.yml` / `native-release.yml` 验证并发布；客户端只 pin 对齐版本并发布自己的 CLI 包。

0.4.x 的旧版 `sdk-upgrade.md` 保留为历史迁移记录（其中预构建原生包流程已不适用于 0.5）；版本切换以 `.github/native-tag`、`Cargo.toml` 与 SDK docs 为准。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。诊断日志嵌入的 ip2region CN 数据按 Apache-2.0 或 MIT 许可使用，许可全文见 `crates/nodestone-diagnostics/data/LICENSE-ip2region.md`，发布归档中同时附带 `LICENSE-ip2region.md`。
