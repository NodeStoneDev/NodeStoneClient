# 升级到 NodeStoneSDK 0.4.0（历史迁移记录）

> **0.5.0 起请以根 [README](../README.md) 和 [0.5.0-rust-core.md](0.5.0-rust-core.md) 为准。**
> 本文描述的 `nodestone-sys` / 预构建 `nodestone-native-*` 包与 CMake 流程属于 0.4.x；
> 0.5 客户端直接依赖 SDK 的 Rust `nodestone-core`，原生层由 SDK 的固定 tag 构建，不再
> 下载 0.4 预构建包。本文以下内容保留为历史迁移记录。

0.4.0 再次破坏 C ABI，同时把 Rust 绑定从本仓库搬到 SDK 仓库的 `bindings/rust/`。

## C ABI 变化

| 结构体 | 0.3.0 | 0.4.0 | 说明 |
| --- | --- | --- | --- |
| `NodestoneOptions` | 144 | 200 | 尾部追加 `metadata_verification`、`metadata_base_url`、`metadata_timeout_seconds`、`version_metadata_ids`、`version_metadata_id_count`、`web_seed_stall_timeout_seconds`、`web_seed_stall_rate_bytes`、`web_seed_dwell_seconds`、`web_seed_stall_limit` 九个字段 |
| `NodestoneBatchResult` | 40 | 48 | 追加 `files_verified`、`files_unverifiable` |
| `NodestoneSeedVersionResult` | — | 88 | 新增（本仓库的 `nodestone-core` 未封装 `seedVersion`） |

开关字段的数值约定也变了：0.3.0 用 `-1` 表示默认、`0` 关闭、`1` 打开；0.4.0 改成 `0` 未设置、`1` 打开（`NODESTONE_ON`）、`2` 关闭（`NODESTONE_OFF`）。`source_filter` 从 0=both / 1=mirrors / 2=origin 改为 0=默认 / 1=both / 2=mirrors / 3=origin。`nodestone_options_init()` 会按库侧 200 字节写满，旧的 144 字节 Rust 结构体会被越界写；新版 `nodestone-sys` 已带 200 字节定义，并改用带尺寸参数的 `nodestone_options_init_ex` / `nodestone_client_create_multi_ex`，`nodestone-sys/tests/layout.rs` 守住尺寸与偏移。

## Rust 绑定搬到 SDK 仓库

本仓库不再包含 `crates/nodestone-sys` 和 `crates/nodestone-core`。它们现在是 NodeStoneSDK 仓库的 `bindings/rust/nodestone-sys` / `bindings/rust/nodestone-core`（版本号与 SDK 一致），客户端通过 Cargo git 依赖固定在 `native-vX.Y.Z` tag 上：

```toml
nodestone-core = { git = "https://github.com/NodeStoneDev/NodeStoneSDK", tag = "native-v0.4.0" }
```

`Cargo.lock` 会把它固定到确切 commit。本仓库保留 `nodestone-cli` 与 `nodestone-matrix` 两个 crate。0.4.0 的 Rust 绑定只做 ABI 对齐，不新增 metadata 校验 / `seed_version` / `set_options` 等 0.4.0 新能力的封装；`Provider::minecraft()` 的默认 URL 与 key 保持不变。

## 客户端侧的变化

* `crates/nodestone-cli/build.rs`：macOS 增加 `@executable_path` rpath。
* 新增 Linux arm64 与 macOS universal2 的发布产物（详见 README）。
* `.github/native-tag` 与 `Cargo.toml` 中 `nodestone-core` 的 git tag 都指向 `native-v0.4.0`。

## 切换原生包的规程（0.4.0 起）

1. SDK 打出 `native-vX.Y.Z`，并在 release 页确认产物齐全（`native.json`、`.sha256`、目标平台资产）。
2. 把 `.github/native-tag` 改成 `native-vX.Y.Z`。
3. 把 `Cargo.toml` 中 `nodestone-core` 的 git tag 改成同一个 `native-vX.Y.Z`。
4. 升 `Cargo.toml` 的 `[workspace.package] version`，运行 `cargo update -p nodestone-core`（或 `cargo test`）让 `Cargo.lock` 跟上，再跑 `fmt` / `clippy` / `test`。
5. 打 `vX.Y.Z` tag 触发 `release.yml`。

不再需要在客户端修改 FFI 结构体：尺寸与偏移由 SDK 仓库的 `bindings/rust/nodestone-sys/tests/layout.rs` 守着，SDK CI 会在 Windows 和 Linux x64 上跑 Rust 的 `fmt` / `clippy` / `test`。

---

以下 0.3.0 / 0.2.0 章节是改动当时的历史记录；0.4.0 起 Rust 绑定已迁到 SDK 仓库，文中涉及的 `crates/nodestone-sys` / `crates/nodestone-core` 路径已不存在。

# 升级到 NodeStoneSDK 0.3.0

0.3.0 是第一次**破坏 C ABI** 的升级，所以客户端侧不能只改 pin：结构体尺寸全变了，而 SDK 无法知道调用方传进来的结构体有多大。

## 尺寸变化（实测，不是估算）

| 结构体 | 0.2.x | 0.3.0 | 说明 |
| --- | --- | --- | --- |
| `NodestoneOptions` | 112 | 144 | 尾部追加 `stall_timeout_seconds`、`max_parallel_torrents`、`upload_rate_limit`、`upload_limits` |
| `NodestoneProvider` | 40 | 48 | 追加 `allow_legacy_signatures` |
| `NodestoneProgress` | 40 | 88 | 追加 `upload_rate`、`download_rate`、`num_peers`、`num_seeds`、`torrent_count`、`total_upload`、`total_download` |
| `NodestoneUploadLimits` | — | 16 | 新增，`{rate_limit, daily_limit}` 两个 `int64` |

危险在于 `nodestone_options_init()` 做的是 `memset(options, 0, sizeof(*options))`——按 **C++ 侧**的大小写。Rust 侧结构体短了，它就是一次越界写。所以 `crates/nodestone-sys/src/lib.rs` 现在有一组 `const` 断言把五个尺寸钉死，`crates/nodestone-sys/tests/layout.rs` 再用 `offset_of_field!` 宏逐个校验字段偏移（`std::mem::offset_of!` 要 Rust 1.77，而本仓库的 `rust-version` 是 1.74，所以宏用 `mem::zeroed()` 加指针相减自己算）。

尺寸对但偏移错同样致命，而偏移错不会崩——它会让 `stall_timeout_seconds` 读到 `client_id` 的尾巴。这就是偏移断言存在的理由。

## 新增的 FFI

多 Provider 与上传配额是这一版的主要新能力，客户端侧已全部接上：

* `nodestone_client_create_multi` + `add_provider` / `provider_count` / `provider_at` / `provider_revision` / `provider_info_free`——一个 `Client` 可以服务多个 Provider。`OwnedProviders` 负责让三层指针（结构体数组、每行的 `urls` 数组、每个 URL 的 `CString`）活到 `Client` 析构。
* `set_upload_limits` / `upload_limits` / `uploaded_today` / `remaining_daily_upload`——配额由引擎按 UTC 自然日计数并持久化。界面上直接显示 `uploadedToday()` 与 `remainingDailyUpload()`，**不要自己再统计一遍**：两套计数器一定会漂移。

`crates/nodestone-core/src/config.rs` 的 `Config.provider` 因此变成 `Config.providers: Vec<Provider>`，`primary_provider()` 保留原来的单 Provider 语义。

## 还有一处必须修的坑（已修）

`crates/nodestone-sys/build.rs` 的 `stage_runtime_libs` 原来写的是「目标已存在就跳过」。换 pin 之后这变成陷阱：`deps/` 里留着一个 0.2.x 的 `nodestone.dll`，头文件却已经是 0.3.0——0.3.0 的头 + 0.2.x 的库 = 112 字节的 options 交给一个按 144 字节 memset 的库。现在改成按内容比较（`same_contents`），不一致就覆盖并打印 `staged`/`refreshed` 计数。

# 升级到 NodeStoneSDK 0.2.0

本文件记录客户端侧为 SDK 0.2.0 做的配套改动与依据，以及此后每次切换原生包 pin（`.github/native-tag`）的规程。

## 背景：SDK 侧的三处变化

1. **版本收敛为单一真源**。此前 SDK 的 `CMakeLists.txt`、`export.h`、UA 各自硬编码 `0.1.0`，导致发布包 `native.json` 说 `0.1.4` 而 DLL 里编的是 `0.1.0`。现在只有一处写点 `project(NodestoneSDK VERSION 0.2.0)`，生成头 `nodestone/nodestone_version.h` 定义 `NODESTONE_SDK_VERSION_STRING`，发布包元数据 `native.json` 的 `sdk_version` 与真正编入二进制的版本一致。
2. **CA 默认使用系统信任库**。SDK 不再需要随包分发 `ca-bundle.crt`，也不再因为找不到 bundle 而抛 `CaBundleMissing(42)`。`NODESTONE_CA_BUNDLE` / `CURL_CA_BUNDLE` / `SSL_CERT_FILE` 保留为可选覆盖。
3. **HTTP 栈从 libcurl 换成 Boost.Beast**（SDK 内部实现细节，本仓库不可见），带来发布包 DLL 闭包大幅缩小：不再有 `libcurl-4.dll`、`libzstd.dll`、`libssh2-1.dll`、`libpsl-5.dll`、`libidn2-0.dll`、`libunistring-5.dll`、`libiconv-2.dll`、`libintl-8.dll`、`libnghttp2-14.dll`、`libnghttp3-9.dll`、`libngtcp2-*.dll`、`libbrotli*.dll`、`zlib1.dll`。

实测参考（SDK 侧、OpenSSL 3.6.2）：`SSL_CTX_set_default_verify_paths()` 给出 121 个锚点，追加 Windows `CertOpenSystemStoreA(0,"ROOT")` 的 59 个后合计 156；在环境里完全没有 `NODESTONE_CA_BUNDLE` / `CURL_CA_BUNDLE` / `SSL_CERT_FILE`、磁盘上也没有 `ca-bundle.crt` 的情况下，`example.com` / `github.com` / `letsencrypt.org` 三个站点均完成 TLS 1.3 握手。因此「去掉 ca-bundle 是安全的」是实测结论，不是推测。

## 客户端侧的对应改动

### 不再枚举库名（`crates/nodestone-sys/build.rs`）

原来的 `let wanted = [...]` 把 24 个 DLL 名 + `ca-bundle.crt` 写成常量，等于把「SDK 曾经打包过什么」当成契约固化：SDK 换闭包后，客户端会继续去找一批已经不存在的库，同时漏掉新闭包。

现在运行时库的集合由**原生包里实际有什么**决定：

* `sdk_runtime_candidates()` 只在 SDK 目录内按 `bin/` → `lib/` → `lib64/` → `build/` → 自身 的顺序找候选；
* `pick_runtime_dir()` 取第一个**确实含有**匹配文件的候选，拿到排序后的文件名列表；
* `stage_runtime_libs()` 逐个复制到 `target/<profile>/deps`，已存在的跳过（保留「已存在则跳过」语义）；Linux 上遇到符号链接用 `copy_symlink` 复刻链接本身，而不是跟随目标——`libfoo.so.4 -> libfoo.so.4.7.0` 正是 `DT_NEEDED` 里记录的名字，复制成普通文件会破坏它。

没有候选目录、或候选目录里一个匹配文件都没有时，`build.rs` **直接构建失败**并说明 `NODESTONE_SDK_DIR` 指错了。这比静默通过更安全：静默通过会产出「构建成功、运行期 DLL 找不到」的包。

`ca-bundle.crt` 是纯可选项：`bin/`、`lib/`、`sdk_dir` 任一位置存在就拷贝，都不存在就什么都不做，不产生错误。

> `NS_ERROR_CA_BUNDLE_MISSING = 42`（`crates/nodestone-sys/src/lib.rs`）与其在 `crates/nodestone-core/src/error.rs` 的映射**保持不变**以维持 ABI 兼容——这个错误码只是不再会被抛出。

### 工作流

* `ci.yml` / `release.yml` 的 `NODESTONE_CA_BUNDLE` 改成**条件 export**：只有原生包里真的有 `ca-bundle.crt` 才设置。
* 所有 `cp .../ca-bundle.crt` 改成容忍缺失（`2>/dev/null || true`），因为这些步骤跑在 `set -euo pipefail` 下。
* `ci.yml` 的诊断输出不再 `grep -E 'libcurl|libssl|libcrypto'`——`libcurl` 会消失，且 `head` 提前关闭管道在 `pipefail` 下会返回非零。改成 `ls sdk/lib | head -n 30 || true`。
* 发布 README 不再把 `ca-bundle.crt` 说成必需。

### 版本

`Cargo.toml` 的 `[workspace.package] version` 当时改为 `0.2.0`，`Cargo.lock` 里三个 workspace 成员的 `version` 同步（第三方依赖版本未动）；0.2.1 时随 pin `native-v0.2.2` 再改到 `0.2.1`。

## 切换原生包的规程

0.2.0 已按下面这套顺序发布，之后每次换 pin 照做即可：

1. SDK 打出 `native-vX.Y.Z`，并在它的 release 页确认产物齐全（含 `native.json` 与 `.sha256`）。
2. 把 `.github/native-tag` 改成 `native-vX.Y.Z`（当前为 `native-v0.3.0`）。
3. 升 `Cargo.toml` 的 `[workspace.package] version`（当前 `0.3.0`），`Cargo.lock` 里三个 workspace 成员的 `version` 同步。
4. 打 `vX.Y.Z` tag 触发 `release.yml`。

顺序不能换：`native-tag` 必须先指向已存在的 native 包，否则 `ci`/`release` 在「Fetch prebuilt native bundle」一步就会因下载 404 失败。

换 pin 之前还有一步不能漏：把 `crates/nodestone-sys/src/lib.rs` 的 `NodestoneOptions` 和新头文件逐字段对齐，再接上 `crates/nodestone-core/src/config.rs` 的 `Options`。SDK 往 `NodestoneOptions` 尾部追加字段，而 `nodestone_options_init()` 按 C++ 结构体大小 `memset`——Rust 侧少一个字段就是越界写。0.3.0 这一版已经对齐完毕，尺寸与偏移由 `crates/nodestone-sys/tests/layout.rs` 守着（见本文开头的表格）。

## 验证记录（本地，2026-12-01）

用两种 `NODESTONE_SDK_DIR` 各跑一遍，证明新逻辑对闭包变化不敏感：

| 场景 | 结果 |
| --- | --- |
| 旧格式包（23 DLL + ca-bundle.crt） | `staged 23 of 23 Windows DLL file(s)`，ca-bundle 一并 stage |
| 同上，第二次构建 | `staged 0 of 23`（已存在则跳过），退出 0 |
| 去掉 ca-bundle.crt 的包 | `staged 23 of 23`，不 stage crt，**退出 0 不报错** |
| 0.2.0 形态包（8 DLL、无 ca-bundle，取自 `C:/build/cmpstrip`，19,158,618 B） | `staged 8 of 8`，退出 0，`nodestone.exe version` 正常打印 |
| 目录里多一个从未出现在任何白名单的名字 | 该文件被 stage（证明无白名单） |
| `NODESTONE_SDK_DIR` 指向没有 `bin/` 的目录 | 构建失败并说明不是原生包 |
