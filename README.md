# NodeStoneClient

NodeStone 生态的 Minecraft Java 版下载 / 做种客户端。它基于 [NodeStoneSDK](https://github.com/NodeStoneDev/NodeStoneSDK) 的 C ABI（底层是自带的魔改 libtorrent 2.1.3，支持 `ns-schemes` / `ns-mirrors` 多源聚合 WebSeed），由 Rust 实现上层逻辑。

功能定位：**下载 Minecraft → 持续做种 → 作为 seeder 参与 BitTorrent v2 / DHT / PEX → 自动跟随清单更新并做种最新版本**。先交付 CLI，`daemon` 常驻进程为后续 Desktop / WebUI 复用同一核心。

## 特性

* **多源聚合下载**：经由 NodeStoneSDK 的魔改 libtorrent，同一文件同时从 Mojang 官方源与 BMCLAPI 等镜像 WebSeed 并发拉取。
* **BitTorrent v2 做种**：把已下载的版本目录直接作为 v2 种子做种，向 DHT / PEX / tracker 宣告，成为生态里的 seeder。
* **清单自动更新**：`daemon` 周期性刷新 Compass 清单（Minisign 验签），发现新版本自动下载并加入做种集。
* **崩溃/重启可恢复**：SDK 不跨会话保留种子，客户端自己把做种集持久化到 `state.json`，daemon 启动时重新挂载。
* **轻量、可移植的核心**：SDK 仓库的 `bindings/rust/nodestone-core` 提供对 C ABI 的安全封装，本仓的 `nodestone-cli` 只是命令行前端与 daemon；后续可被 Desktop / WebUI 直接依赖。
* **吞吐矩阵**：内置 `nodestone matrix` 基准（自 Tongstone 移植），对比 plain HTTP 与 NodeStoneSDK 多源引擎在不同并发度 / 源过滤下的吞吐，见 [docs/matrix.md](docs/matrix.md)。

## 工作区结构

```
crates/
├── nodestone-matrix # 吞吐矩阵基准：plain / ns 引擎、抽样、报告（`nodestone matrix`）
└── nodestone-cli   # clap 命令行前端 + daemon
```

`nodestone-sys`（手写 FFI 与 build.rs）和 `nodestone-core`（安全封装）自 SDK 0.4.0 起位于 NodeStoneSDK 仓库的 `bindings/rust/`，本仓通过 Cargo git 依赖固定在 `native-v0.4.0` tag 上。

## 依赖原生成件

本仓库不编译 C/C++ 侧的原生层，也不维护 Rust FFI 绑定。构建/运行时需要一个**预构建原生包**（由 NodeStoneSDK 的 `native-release` 工作流按平台发布），以及 SDK 仓库的 Rust 绑定（由 Cargo 按 tag 拉取）。

SDK 0.4.0 发布五个平台原生包；客户端发布其中四个平台（Windows x64、Linux x64/arm64、macOS universal2）：

**Windows** — `nodestone-native-windows-x64.zip`（SDK 另有 `nodestone-native-windows-arm64.zip`）：

```
nodestone-native-windows-x64/
├── include/nodestone/*.h      # C ABI 头文件
├── lib/libnodestone.dll.a     # GNU 导入库
└── bin/nodestone.dll          # 唯一二进制（+ ca-bundle.crt，可选）
```

自 `native-v0.2.1` 起 `bin/` 里只有 `nodestone.dll` 一个文件：libtorrent、
OpenSSL、SQLite 和 MinGW 运行时都静态链进它，导入表只剩 Windows 自带的系统
DLL 与 UCRT 的 `api-ms-win-crt-*`。`native-v0.2.0` 及以前是 8 个 DLL 的动态
闭包。`build.rs` 不关心这个差异——它枚举 `bin/` 下的所有 `.dll` 并逐个 stage。

**Linux** — `nodestone-native-linux-x64.tar.gz` / `nodestone-native-linux-arm64.tar.gz`（同为 `native-v*` tag）：

```
nodestone-native-linux-x64/
├── include/nodestone/*.h            # C ABI 头文件
├── lib/libnodestone.so*             # 共享库（SONAME libnodestone.so.0）
└── lib/ca-bundle.crt                # 可选
```

自 `native-v0.2.1` 起没有 libtorrent 与 OpenSSL 的 `.so` 了：`libnodestone.so`
的 `NEEDED` 只剩 `libc.so.6`、`libm.so.6` 和动态加载器，`RPATH` 是 `$ORIGIN`。
`lib/` 下的 `libnodestone.so`、`libnodestone.so.0` 是指向 `libnodestone.so.0.2.1`
的符号链接。

> **CA 证书**：SDK 0.2.0 起**默认使用系统信任库**，不再需要随包分发 `ca-bundle.crt`，也不会再因为找不到 bundle 而抛 `CaBundleMissing(42)`。`NODESTONE_CA_BUNDLE` / `CURL_CA_BUNDLE` / `SSL_CERT_FILE` 保留为**可选覆盖**。实测（OpenSSL 3.6.2）：`SSL_CTX_set_default_verify_paths()` 给出 121 个锚点，追加 Windows `CertOpenSystemStoreA(0,"ROOT")` 的 59 个后合计 156；在完全没有上述环境变量、磁盘上也没有 `ca-bundle.crt` 的情况下，`example.com` / `github.com` / `letsencrypt.org` 均完成 TLS 1.3 握手。

> 说明：`native-v0.2.0` 及以前的 Linux 包里闭包 `.so` 大多**只带版本化文件名**（如 `libcurl.so.4.7.0`），其 ELF `SONAME` 是 `libcurl.so.4`，而包内**没有**对应的符号链接，`release.yml` 打包时用 Python 按 `DT_SONAME` 自动补建。自 0.2.1 起闭包不存在了，这条不再适用；`libnodestone.so` 自己的两个符号链接由 SDK 打包流程直接写入。

**macOS** — `nodestone-native-macos-universal2.tar.gz`：

```
nodestone-native-macos-universal2/
├── include/nodestone/*.h
└── lib/
    ├── libnodestone.0.4.0.dylib   # x86_64 + arm64（universal2）
    ├── libnodestone.0.dylib -> libnodestone.0.4.0.dylib
    └── libnodestone.dylib -> libnodestone.0.dylib
```

dylib 的 install name 是 `@rpath/libnodestone.0.dylib`，最低 macOS 11.0。libtorrent / OpenSSL / SQLite / zlib 都静态链进 dylib，libc++ 与 libSystem 使用系统动态库。macOS 原生包只做 ad-hoc 签名（不使用 Developer ID、未公证）；从网络下载后首次运行若被 Gatekeeper 拦截，可执行 `xattr -dr com.apple.quarantine <路径>` 或右键“打开”。

`build.rs` 会在以下位置查找原生包（任一命中即可）：

1. `NODESTONE_SDK_DIR` 环境变量指向的目录
2. 仓库根下的 `sdk/`（CI 就是解压到这里）
3. 同级 checkout `../NodeStoneSDK`
4. 同级 `NodeStoneSDK/build`

（SDK 仓库内开发 Rust 绑定时还会查找仓库内的构建产物，详见 `bindings/rust/README.md`。）

**Windows**：命中原生包后，`build.rs` 会把 `sdk/bin` 里的**所有** `.dll` 复制到目标目录（不做库名白名单），使 `cargo run` / 产物直接可运行（不再依赖系统 PATH 里的 MSYS2 DLL）。`ca-bundle.crt` 若存在则一并复制，不存在则跳过且不报错。若 `sdk/bin` 不存在或里面一个 DLL 都没有，`build.rs` 会直接**构建失败**并说明 `NODESTONE_SDK_DIR` 指错了——而不是静默产出一个运行期才炸的包。

**Linux**：`build.rs` 链接 `sdk/lib/libnodestone.so`，并把 `sdk/lib` 里的 `.so` 闭包（含 SONAME 符号链接）复制到目标目录；`nodestone` 可执行文件由 `crates/nodestone-cli/build.rs` 注入 `$ORIGIN` 的 `DT_RPATH`（`-Wl,--disable-new-dtags`，保证传递依赖也生效），因此把运行时 `.so` 闭包放在可执行文件同目录即可直接运行，无需 `LD_LIBRARY_PATH`。

**macOS**：`build.rs` 链接 `sdk/lib/libnodestone.dylib`，并把 `sdk/lib` 里的 `.dylib` 闭包（含版本符号链接）复制到目标目录；`nodestone` 可执行文件由 `crates/nodestone-cli/build.rs` 注入 `@executable_path` rpath。发布包把 `nodestone` 与 dylib 放在同一目录。

## 构建

前置：Rust ≥ 1.74（stable 工具链即可）。Windows 需目标 `x86_64-pc-windows-gnu` 与 MSYS2 UCRT64 的 gcc；Linux 用原生 `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu`（只需系统 C 链接器）；macOS 需 Xcode Command Line Tools，目标 `aarch64-apple-darwin` / `x86_64-apple-darwin`。

```bash
# Windows
unzip nodestone-native-windows-x64.zip -d sdk-tmp
mv sdk-tmp/nodestone-native-windows-x64 sdk
cargo build --release --target x86_64-pc-windows-gnu
# 产物：target/x86_64-pc-windows-gnu/release/nodestone.exe，需把 sdk/bin 的 DLL 放同目录（ca-bundle.crt 可选）

# Linux
mkdir -p sdk-tmp && tar -xzf nodestone-native-linux-x64.tar.gz -C sdk-tmp
mv sdk-tmp/nodestone-native-linux-x64 sdk
export NODESTONE_SDK_DIR="$PWD/sdk"
cargo build --release --target x86_64-unknown-linux-gnu
# 产物：target/x86_64-unknown-linux-gnu/release/nodestone，运行时把 sdk/lib 的 *.so* 放同目录（ca-bundle.crt 可选）

# macOS（arm64 或 x86_64 主机）
mkdir -p sdk-tmp && tar -xzf nodestone-native-macos-universal2.tar.gz -C sdk-tmp
mv sdk-tmp/nodestone-native-macos-universal2 sdk
export NODESTONE_SDK_DIR="$PWD/sdk"
cargo build --release
# 产物：target/release/nodestone，运行时把 sdk/lib 的 *.dylib 放同目录（ca-bundle.crt 可选）
```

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

# 吞吐矩阵（从 Tongstone 工具移植，见 docs/matrix.md）
nodestone matrix info                                   # 链接的 SDK / NCP / libtorrent 版本
nodestone matrix list                                   # 清单里的 torrent
nodestone matrix files minecraft-1.21-full --limit 10   # 文件与源覆盖
nodestone matrix run minecraft-1.21-full --engine plain --sources origin --max-files 20 --timeout 300
nodestone matrix run minecraft-1.21-full --engine ns --sources both --stall-timeout -1 --dry-run
```

全局选项：`--cache-dir`、`--download-dir`、`--state-file`、`--tracker <URL>`（可重复，追加到每个种子）、`-q/--quiet`。

数据目录默认 `%LOCALAPPDATA%\NodeStone`（可用 `NODESTONE_DATA_DIR` 覆盖），内含 `cache/`、`downloads/`、`state.json`。
`matrix` 另接受 `--work-dir`（环境变量 `NODESTONE_MATRIX_WORK`，默认 `nodestone-matrix-work`）和 `--json`；
完整选项与超时语义见 [docs/matrix.md](docs/matrix.md)。

## 做种与 daemon 的工作方式

1. `seed`/`daemon` 先 `get_torrent` 把版本的文件树展开（SDK 必须展开后才能 `fetch_files`）。
2. `seed_torrent(torrent_file, content_path=download_dir)` 把下载目录挂载为做种源，SDK 用 `force_recheck` 做真实哈希校验后进入 seeding。
3. daemon 把做种集写入 `state.json`；每次启动读回并对每个 enabled 种子重新 `seed_torrent`（SDK 不跨会话保留），再循环 `service_seed`。
4. 每轮 `refresh_manifest`，若清单 revision 变化就重新挑选目标（默认最新的 `*-full`）下载并加入做种。加 `--all` 则做种清单中所有 torrent（全量 seeder）；只有 raw-file/integrated 交付、缺少 torrent 元数据的条目会被跳过。

## CI / 发布

* `.github/native-tag`：**唯一**指定配套原生包的版本，单行内容形如 `native-v0.4.0`。`ci.yml`、`platform-tests.yml` 与 `release.yml` 都从这里读；`Cargo.toml` 中 `nodestone-core` 的 git tag 与它保持一致（切版本时两处一起改）。
* `.github/workflows/ci.yml`：轻量 CI，`windows-latest` + `ubuntu-latest` 矩阵。下载对应平台的 NodeStoneSDK 预构建原生包，**先比对 release 上的 `.sha256` 再解包**，然后跑 Rust 侧 `fmt` / `clippy -D warnings` / `build` / `test` / 冒烟；Linux 额外校验 `$ORIGIN` rpath 并按发布布局（补 SONAME 符号链接、不设 `LD_LIBRARY_PATH`）做一次运行时冒烟。`NODESTONE_CA_BUNDLE` 只在原生包里**确实存在** `ca-bundle.crt` 时才 export。
* `.github/workflows/platform-tests.yml`：**仅手动触发**（Actions → Platform Tests → Run workflow，选择 `all` / `linux-arm64` / `macos-arm64` / `macos-x86_64`）。普通 push/PR 不自动跑这些新平台；它们在 `ubuntu-22.04-arm`、`macos-15`、`macos-15-intel` 上执行同样的 fmt / clippy / test / 打包布局冒烟。
* `.github/workflows/release.yml`：打 `v*` tag 时构建 release 产物，同一 release 下发布四份（各附 `.sha256`）：
  * `nodestone-<版本>-windows-x64.zip`（exe + DLL 闭包 + 头文件；ca-bundle.crt 若存在则一并带上）
  * `nodestone-<版本>-linux-x64.tar.gz`（`nodestone` + 完整 `.so` 闭包 + SONAME 符号链接 + 头文件 + README；ca-bundle.crt 若存在则一并带上）
  * `nodestone-<版本>-linux-arm64.tar.gz`（同上；在 `ubuntu-22.04-arm` 上原生构建，**glibc 下限 2.35**）
  * `nodestone-<版本>-macos-universal2.tar.gz`（x86_64 与 arm64 slice 分别构建后 `lipo` 合并为通用 `nodestone`；包含通用 dylib、头文件与 README；最低 macOS 11.0，仅 ad-hoc 签名、未公证）

> 四份产物先 `gh release view || gh release create` 再 `gh release upload --clobber`，并发安全。macOS 包额外由 `macos-bundle` job 校验 `lipo -archs`、`otool -L`（`@rpath/libnodestone.0.dylib`、`@executable_path` rpath）并做运行时冒烟。
>
> 原生层（魔改 libtorrent + SDK）在 NodeStoneSDK 仓库的 `ci.yml` 与 `native-release.yml` 中验证，客户端只负责 pin 对齐与打包。
>
> 每次切换 NodeStoneSDK 原生包的完整步骤与依据见 [docs/sdk-upgrade.md](docs/sdk-upgrade.md)。自 0.4.0 起 Rust 绑定（`nodestone-sys` / `nodestone-core`）由 SDK 仓库的 `bindings/rust/` 维护，客户端不再有手写 FFI 结构体或 layout 守护。

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
