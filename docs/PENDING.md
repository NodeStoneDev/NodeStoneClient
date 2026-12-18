# PENDING

0.5.0-pre.1 之后仍然明确的待办与已知取舍。0.5 的设计和不变量见
[0.5.0-rust-core.md](0.5.0-rust-core.md)；当前版本对使用者的限制以根
[README](../README.md) 的“已知限制”为准。旧的 0.4 预构建原生包流程记录保留在
[sdk-upgrade.md](sdk-upgrade.md)，仅作历史参考。

## 功能缺口

- `fail_fast` 与 `max_parallel_torrents` 目前仅被配置解析，批处理仍按顺序执行。
- `set_options` 返回结构化不支持错误；`detect_network_cost` 没有自动探测。
- 磁力链接投递以及仅有磁力链接的种子返回明确错误。
- HTTP 层没有自动重试/退避；错误带 `retryable` 标志，由调用方决定重试。
- `service_seed` / 做种恢复、跨平台停止与暂停路径仍需真实网络和长时间运行覆盖。

## 跨平台与发布

- 尚未在 Linux/macOS 上运行真实网络下载与做种；0.5 的真实网络验收目前只有
  Windows 本机的完整版本下载、loopback peer-only 回取和 30 分钟做种。
- 发布包不包含 macOS x86_64（仅 arm64，ad-hoc 签名且未公证）；Linux 包要求
  glibc ≥ 2.35。
- 0.5.0 之前需完成 Java/.NET 发布包在真实网络下的验收，以及与 0.4 plain/ns 的
  同环境性能对比。

## 常驻服务

`daemon` 目前是前台进程。后续可加系统服务集成（Windows Service / systemd）以及
Status/控制接口，为 Desktop / WebUI 提供 RPC。
