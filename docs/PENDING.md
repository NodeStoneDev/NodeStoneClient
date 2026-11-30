# PENDING

待办与已知取舍，供后续迭代参考。

## P-1 补全「从源码」完整 CI

当前 CI 是**轻量模式**：从 NodeStoneSDK 的 `native-v*` 预编译 release 下载原生包，只编译/测试 Rust 侧。
好处是 CI 快、稳定；代价是原生层（魔改 libtorrent + NodeStoneSDK）的改动不会在本仓库 CI 里被验证。

后续要补一条「完整 CI」：在 CI 里直接从源码编译 libtorrent-ns（分支 `NS`，已内置 ns-schemes/ns-mirrors 补丁）+ NodeStoneSDK，再构建本客户端。可参考 NodeStoneSDK 的 `.github/workflows/native-release.yml` 的构建步骤。

现状补充：原生层已有两处自动化回归——`libtorrent-ns` 的 `Nodestone` 工作流（双平台 `asserts=ON` 构建 + `test_nodestone` 等套件）与 NodeStoneSDK 的 `ci.yml`（从源码整链重编 + `ctest`）。本仓库缺的是「客户端与当前原生头文件 ABI 是否对齐」这一环：`.github/native-tag` 指向的原生包一旦落后于 Rust 侧的 `NodestoneOptions` 镜像，结构体布局错位不会编译报错，只会在运行时读到坏指针（2026-11-30 的 `manifest` 段错误即此类）。

## P-2 Linux 预编译产物（已接入）

已接入（`native-v0.1.1` 起）：

1. NodeStoneSDK 侧已发布 `nodestone-native-linux-x64.tar.gz`（`lib/` 下为自包含非 glibc `.so` 闭包，构建于 ubuntu-22.04 ⇒ glibc ≥ 2.35）。
2. `.github/workflows/release.yml` 增加 `linux` job（`ubuntu-22.04`，target `x86_64-unknown-linux-gnu`），打包 `nodestone-<ver>-linux-x64.tar.gz`（含二进制 + `.so` 闭包 + SONAME 符号链接 + 头文件 + README；`ca-bundle.crt` 自 SDK 0.2.0 起为可选）。
3. `build.rs` 的 Linux 分支链接 `sdk/lib/libnodestone.so`，并把 `sdk/lib` 里的 `.so` 闭包按目录枚举复制到目标目录（不按库名白名单）。`crates/nodestone-cli/build.rs` 给二进制注入 `$ORIGIN` 的 `DT_RPATH`（`-Wl,--disable-new-dtags` 保证传递依赖生效），因此把 `.so` 闭包放二进制同目录即可直接运行。

遗留注意：原生包里的闭包 `.so` 只带版本化文件名（如 `libcurl.so.4.7.0`，SONAME 为 `libcurl.so.4`），包内没有对应 SONAME 符号链接；`release.yml` 打包时已用 Python 按 DT_SONAME 自动补建。（0.2.0 起闭包只剩 Boost/OpenSSL/sqlite 那几个，机制不变。）

## P-3 下载速度优化（来自 SDK 侧基准）

SDK 聚合下载实测约 3.4 MiB/s，比单源 curl 直连（官方 9–12 MiB/s、BMCLAPI 7 MiB/s）慢约 3×。瓶颈在引擎 WebSeed 分片路径（piece_length 16KiB 时 Range 粒度小）。可考虑：调大 `packer.piece_length`、提高并发 Range 数、直连（不走本地代理）。属 SDK/打包侧优化，非本仓库问题。

## P-4 常驻服务化

`daemon` 目前是前台进程。后续可加系统服务集成（Windows Service / systemd）以及 Status/控制接口，为 Desktop / WebUI 提供 RPC。
