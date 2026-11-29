# PENDING

待办与已知取舍，供后续迭代参考。

## P-1 补全「从源码」完整 CI

当前 CI 是**轻量模式**：从 NodeStoneSDK 的 `native-v*` 预编译 release 下载原生包，只编译/测试 Rust 侧。
好处是 CI 快、稳定；代价是原生层（魔改 libtorrent + NodeStoneSDK）的改动不会在本仓库 CI 里被验证。

后续要补一条「完整 CI」：在 CI 里直接从源码编译 libtorrent-ns（分支 `NS`，已内置 ns-schemes/ns-mirrors 补丁）+ NodeStoneSDK，再构建本客户端。可参考 NodeStoneSDK 的 `.github/workflows/native-release.yml` 的构建步骤。

## P-2 Linux 预编译产物

目前只发布 Windows x86_64 预编译包。工作区与 `release.yml` 的打包步骤已预留结构，接入 Linux 需要：
1. NodeStoneSDK 侧发布对应平台的原生包（`nodestone-native-linux-x64.zip`）；
2. 在 `.github/workflows/release.yml` 追加一个 `linux` job（`ubuntu-latest`，target `x86_64-unknown-linux-gnu`），解压对应原生包后同样构建 + 打包。
`build.rs` 里的 DLL 搬运逻辑目前仅 Windows 生效，Linux 需要处理 `.so` 的 `rpath` / 随包分发。

## P-3 下载速度优化（来自 SDK 侧基准）

SDK 聚合下载实测约 3.4 MiB/s，比单源 curl 直连（官方 9–12 MiB/s、BMCLAPI 7 MiB/s）慢约 3×。瓶颈在引擎 WebSeed 分片路径（piece_length 16KiB 时 Range 粒度小）。可考虑：调大 `packer.piece_length`、提高并发 Range 数、直连（不走本地代理）。属 SDK/打包侧优化，非本仓库问题。

## P-4 常驻服务化

`daemon` 目前是前台进程。后续可加系统服务集成（Windows Service / systemd）以及 Status/控制接口，为 Desktop / WebUI 提供 RPC。
