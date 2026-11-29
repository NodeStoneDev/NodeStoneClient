# NodeStoneClient

NodeStone 生态的 Minecraft Java 版下载 / 做种客户端。它基于 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 的 C ABI（底层是自带的魔改 libtorrent 2.1.3，支持 `ns-schemes` / `ns-mirrors` 多源聚合 WebSeed），由 Rust 实现上层逻辑。

功能定位：**下载 Minecraft → 持续做种 → 作为 seeder 参与 BitTorrent v2 / DHT / PEX → 自动跟随清单更新并做种最新版本**。先交付 CLI，`daemon` 常驻进程为后续 Desktop / WebUI 复用同一核心。

## 特性

* **多源聚合下载**：经由 NodeStoneSDK 的魔改 libtorrent，同一文件同时从 Mojang 官方源与 BMCLAPI 等镜像 WebSeed 并发拉取。
* **BitTorrent v2 做种**：把已下载的版本目录直接作为 v2 种子做种，向 DHT / PEX / tracker 宣告，成为生态里的 seeder。
* **清单自动更新**：`daemon` 周期性刷新 Compass 清单（Minisign 验签），发现新版本自动下载并加入做种集。
* **崩溃/重启可恢复**：SDK 不跨会话保留种子，客户端自己把做种集持久化到 `state.json`，daemon 启动时重新挂载。
* **轻量、可移植的核心**：`nodestone-core` 是对 SDK C ABI 的安全封装，`nodestone-cli` 只是薄薄一层；后续可被 Desktop / WebUI 直接依赖。

## 工作区结构

```
crates/
├── nodestone-sys   # 手写的 SDK C ABI extern "C" 绑定 + build.rs（定位/搬运原生 DLL）
├── nodestone-core  # 安全封装：Client / 类型 / 错误 / 配置
└── nodestone-cli   # clap 命令行前端 + daemon
```

## 依赖原生成件

本仓库不编译 C/C++ 侧的原生层。构建/运行时需要一个**预构建原生包** `nodestone-native-windows-x64.zip`（由 NodeStoneSDK 的 `native-release` 工作流发布），包含：

```
nodestone-native-windows-x64/
├── include/nodestone/*.h      # C ABI 头文件
├── lib/libnodestone.dll.a     # GNU 导入库
└── bin/nodestone.dll + *.dll + ca-bundle.crt   # 运行时 DLL 闭包
```

`build.rs` 会在以下位置查找原生包（任一命中即可）：

1. `NODESTONE_SDK_DIR` 环境变量指向的目录
2. 仓库根下的 `sdk/`（CI 就是解压到这里）
3. 同级 checkout `../NodeStoneSDK`
4. 同级 `NodeStoneSDK/build`

命中原生包后，`build.rs` 会把运行时 DLL 闭包复制到目标目录，使 `cargo run` / 产物直接可运行（不再依赖系统 PATH 里的 MSYS2 DLL）。

## 构建

前置：Rust ≥ 1.74，Windows 目标 `x86_64-pc-windows-gnu`，以及 MSYS2 UCRT64 的 gcc（用于链接 GNU 目标）。

```bash
# 把预构建原生包解压到仓库根的 sdk/
unzip nodestone-native-windows-x64.zip -d sdk-tmp
mv sdk-tmp/nodestone-native-windows-x64 sdk

cargo build --release --target x86_64-pc-windows-gnu
```

产物：`target/x86_64-pc-windows-gnu/release/nodestone.exe`。运行前把 `sdk/bin` 里的 DLL 与 `ca-bundle.crt` 放在 exe 同目录（或设置 `NODESTONE_CA_BUNDLE` 指向 `ca-bundle.crt`）。

## 使用

```bash
nodestone version                       # SDK / NCP / libtorrent 版本与目录
nodestone manifest                      # 拉取并验签清单，打印 revision 与种子数
nodestone list                          # 列出清单里的种子
nodestone list --filter 1.21 --json     # 过滤 / JSON 输出

nodestone download minecraft-1.21-full              # 下载某版本全部文件
nodestone download minecraft-1.21-full --meta-only  # 只解析元数据
nodestone download minecraft-1.21-full --report dl.json

nodestone seed minecraft-1.21-full     # 做种并确认（卡住则默认 120s 超时退出）
nodestone seed minecraft-1.21-full --watch   # 常驻做种

nodestone status                        # 查看已登记种子的状态
nodestone remove minecraft-1.21-full    # 从做种集中移除（unenroll）

nodestone daemon                        # 常驻：自动更新清单 + 下载 + 做种最新版本
nodestone daemon --once                 # 只跑一轮（测试 / cron）
nodestone daemon --all                  # 做种清单里所有 torrent（全量 seeder）
nodestone daemon --all --no-download    # 只做种本地已有的文件（如复用的文件缓存）
nodestone daemon --name minecraft-1.21-full --refresh-interval 300 --no-download
```

全局选项：`--cache-dir`、`--download-dir`、`--state-file`、`--tracker <URL>`（可重复，追加到每个种子）、`-q/--quiet`。

数据目录默认 `%LOCALAPPDATA%\NodeStone`（可用 `NODESTONE_DATA_DIR` 覆盖），内含 `cache/`、`downloads/`、`state.json`。

## 做种与 daemon 的工作方式

1. `seed`/`daemon` 先 `get_torrent` 把版本的文件树展开（SDK 必须展开后才能 `fetch_files`）。
2. `seed_torrent(torrent_file, content_path=download_dir)` 把下载目录挂载为做种源，SDK 用 `force_recheck` 做真实哈希校验后进入 seeding。
3. daemon 把做种集写入 `state.json`；每次启动读回并对每个 enabled 种子重新 `seed_torrent`（SDK 不跨会话保留），再循环 `service_seed`。
4. 每轮 `refresh_manifest`，若清单 revision 变化就重新挑选目标（默认最新的 `*-full`）下载并加入做种。加 `--all` 则做种清单中所有 torrent（全量 seeder）；只有 raw-file/integrated 交付、缺少 torrent 元数据的条目会被跳过。

## CI / 发布

* `.github/workflows/ci.yml`：轻量 CI。下载 NodeStoneSDK 的预构建原生包，然后只跑 Rust 侧 `fmt` / `clippy -D warnings` / `build` / `test` / 冒烟。
* `.github/workflows/release.yml`：打 `v*` tag 时构建 release 产物，打包成 `nodestone-<版本>-windows-x64.zip`（含 exe + DLL 闭包 + ca-bundle + 头文件）并附 `SHA256SUMS` 发布。

> 当前只发布 **Windows x86_64** 预编译产物；工作区与打包步骤已预留结构，后续接入 Linux 只需再提供对应平台的原生包并追加一个 job。
>
> 完整（从源码编译 libtorrent + SDK）的 CI 暂缓，待后续补齐。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
