# PENDING

0.5.1 发布之后仍然明确的待办与已知取舍。0.5 的设计和不变量见
[0.5.0-rust-core.md](0.5.0-rust-core.md)；当前版本对使用者的限制以根
[README](../README.md) 的“已知限制”为准。旧的 0.4 预构建原生包流程记录保留在
[sdk-upgrade.md](sdk-upgrade.md)，仅作历史参考。

## 功能缺口

- 磁力链接投递以及仅有磁力链接的种子仍返回明确错误（引擎已能把磁力元数据导出为 `.torrent`，但下载编排尚未接入）。
- HTTP 层不会对普通网络错误自动重试/退避；错误带 `retryable` 标志，由调用方决定重试（过期直链刷新重试一次除外）。
- `service_seed` / 做种恢复、跨平台停止与暂停路径仍需真实网络和长时间运行覆盖。
- 真实网络验收：macOS 真实下载与做种、跨公网节点/代理回归、Java/.NET 发布包真实网络验收仍未完成；Windows 本机与 Linux（lan150、ali121）已有 0.5.1 的完整版本下载与三节点吞吐测试记录。
- 与 0.4 `plain`/`ns` 的同环境性能对比尚未执行；SDK 的性能门槛需先采集固定硬件基线。

## 跨平台与发布

- 发布包不包含 macOS x86_64（仅 arm64，ad-hoc 签名且未公证）；Linux 包要求
  glibc ≥ 2.35。
- 真实网络与干净安装验收步骤见 SDK 的 `docs/real-network-acceptance.md`；结果需按该清单记录后归档。

## 常驻服务

`daemon` 目前是前台进程。后续可加系统服务集成（Windows Service / systemd）以及
Status/控制接口，为 Desktop / WebUI 提供 RPC。
