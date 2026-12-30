# 吞吐矩阵（`nodestone matrix`）

`nodestone matrix` 从 Tongstone 工具移植而来，用来回答一个可以用数字验证的问题：
**让 Mojang 官方源与 BMCLAPI 等镜像同时竞争（NodeStoneSDK 的多源聚合）是否真的更快，快在哪种并发度上？**

它直接挂在内置的 `nodestone` 二进制下，不单独发布 `tongstone` 可执行文件；实现放在工作区的
`crates/nodestone-matrix`（引擎与报告）和 `crates/nodestone-cli/src/matrix.rs`（子命令前端）。
Tongstone 原仓库的矩阵功能已完整迁入本仓，原仓库保留为只读归档。

## 子命令

| 命令 | 作用 |
| --- | --- |
| `nodestone matrix info` | 打印链接的 SDK / NCP / libtorrent 版本与解析出的 SDK 目录（排查问题的第一步） |
| `nodestone matrix list [--long]` | 列出签名清单里的 torrent；`--long` 额外显示交付类型与大小 |
| `nodestone matrix files <TORRENT> [--limit N]` | 展开某个 torrent 的真实文件，列出每个文件的官方 URL 与已验证清单镜像 URL（默认打印 20 个文件） |
| `nodestone matrix run [TORRENT] [选项]` | 运行吞吐矩阵 |

`<TORRENT>` 可以是 64 位 info-hash、完整名称，或唯一前缀。

### `run` 选项

| 选项 | 默认值 | 说明 |
| --- | --- | --- |
| `--rounds <N>` | `1` | 每个 cell 跑几轮；报告取最好的一轮 |
| `--engine <ENGINE>` | 全部 | 只测指定引擎：`plain`、`ns`；可重复 |
| `--sources <FILTER>` | 全部 | 只测指定源过滤：`origin`、`mirror`、`both`；可重复 |
| `--max-files <N>` | 不限 | 按步长在整个 torrent 里抽样至多 N 个文件 |
| `--max-bytes <BYTES>` | 不限 | 测量负载上限 |
| `--timeout <SECONDS>` | `600` | 单个 cell 的墙钟期限；`0` 表示不设期限 |
| `--keep` | 关闭 | 保留每个 cell 下载的文件，而不是测完删除 |
| `--out <FILE>` | 无 | 把完整报告写入文件；`.json` 结尾输出 JSON |
| `--dry-run` | 关闭 | 只打印会运行的 cell id 后退出 |
| `-v` / `-vv` | 无 | `-v` 显示失败原因与 SDK 自身日志，`-vv` 再显示每次 URL 尝试 |
| `--stall-timeout <SECONDS>` | 未设 | 仅 `ns` cell 的负载停滞窗口；未设或 `0` 使用 SDK 默认值 30，**负值禁用该检查** |
| `--peers <on\|off>` | `on` | 仅 `ns` cell 的 BitTorrent peer 开关；plain cell 不受影响 |
| `--web-seeds <on\|off>` | `on` | web seed 开关；`off` 时不运行 plain HTTP cell |
| `--log[=<FILE>]` | 关闭 | 为整个 matrix 运行写一个诊断日志；不带值时写入数据目录 `logs/` |

`--work-dir`（环境变量 `NODESTONE_MATRIX_WORK`，默认 `nodestone-matrix-work`）指定缓存、下载与
报告目录；`--json` 输出机器可读 JSON。两个选项对 `matrix` 的所有子命令生效，可以写在子命令
之前或之后。

## 引擎与矩阵

* `plain`：朴素并行 HTTP 下载（`ureq`），每线程按队列取文件，每个文件一条连接，不涉及
  BitTorrent，也不保留重试；URL 顺序与源过滤由 `SourceMap` 决定。
* `ns`：NodeStoneSDK 引擎，按 `Options.max_web_seed_connections` 与 `source_filter` 配置。
  `--stall-timeout` 未设或为 `0` 时，将 SDK 默认的 30 秒传给 SDK 的
  `stall_timeout_seconds`；负值原样传递以禁用停滞检查，正值原样作为秒数传递。
  矩阵计划与 `ns` 启动事件记录的是实际传给 SDK 的有效值。

源映射按 NCP v0.12：`SourceMap` 只从 torrent 的 `info["ns-schemes"]` 读取 origin 的
scheme（缺省等价于 `https`），不再读取 v0.11 的 `info["ns-mirrors"]`。镜像表来自
SDK 验签后的 provider 清单：`matrix` 通过 `Client::web_seed_mirror_sources()` 取得
`WebSeedMirrorSource` 列表，再对每个文件的 origin URL 调用
`WebSeedMirrorSource::candidates()`，按 §3.5 的挂载规则（origin host + 归一化子路径、
`${PROVIDER_URL}` / `${NAMESPACE}` / `${REVISION}` 展开）得到官方 URL 与镜像 URL。
清单里的坏挂载只丢弃该镜像候选，不回退到 torrent 内的旧字段；origin WebSeed 本身由
SDK 引擎处理。provider 列表与 CLI 共用 `--provider-config`（见 [providers.md](providers.md)）。

默认矩阵是 `plain`（并发 1 / 32 / 64 / 128）与 `ns`（并发 3 / 32 / 64 / 128）分别跑
`origin`、`mirror`、`both` 三种源过滤，共 24 个 cell。`mirror` 过滤下没有任何镜像覆盖的
主机不计入失败，而是在报告里标为 `skipped`。SDK 默认并发为 64；矩阵中的 `3` 是低并发对照档，
不是 SDK 默认值。`--peers` / `--web-seeds` 与 `--log` 对每个 cell 生效，并记录在 cell 事件与
日志头部；`--log` 整个矩阵只生成一个文件。

## 诊断日志

`nodestone log on|off` 持久开关日志，设置在数据目录的 `settings.json`；`--log` 只对当前
`matrix run` 生效并覆盖持久开关。日志是 gzip NDJSON（`.nslog.gz`），每条记录带单调序号与
毫秒时间戳，文件开头为 `header`，结尾为 `footer`。运行中的 cell 事件、20 Hz 总量采样与
10 Hz 引擎明细采样穿插写入，所有 cell 共用该文件，并通过 `cell` 字段区分。

引擎明细包含每个 torrent 的状态、每个 peer 的地址/客户端/标志/累计字节与速率（附带
CN 公网 GeoIP）、每个 web seed 的 URL/组/lane/累计字节/状态，以及 NS scheduler
group、entry 和 lane target。总量采样还携带 libtorrent 的 `session_stats` 数值，引擎
事件来自 libtorrent alert（含 `type` 字段）和 SDK 自身的事件。直链 HTTP 在下载层记录
请求开始与结束事件（URL 已去凭据、查询串和片段），并记录每跳重定向、响应和状态重试
（`http_hop_start`、`http_redirect`、`http_response`、`http_retry`）；plain 引擎记录每次
URL 请求、重试、每文件结果与超时。peers 为空时不会伪造连接事件；用
`nodestone log inspect <FILE>` 可在本机流式读取并汇总，`--json` 输出机器可读结果。
汇总按任务/矩阵 cell（ `cell#r<round>`，普通命令用命令名）同时给出下载速度曲线：
每 1 秒一桶、取桶内最高瞬时速率，桶数超过 600 时合并相邻桶并把桶宽翻倍；文本模式打印
`speed curve <key>` 行和柱状图，JSON 模式为 `speed_curves` 对象。同一曲线也会在日志
footer 的 `speed_curves` 中保存一份，供缺少总量采样时回退使用。
日志不上传；关闭时 Client 不启动采样线程、不加载 GeoIP 库，也不创建文件。

## 超时语义

`--timeout` 是**整个 cell** 的墙钟期限，两个引擎都遵守：

* `plain`：`connect` 超时与 `read` 超时分别取 `min(15s, timeout)`、`min(60s, timeout)`；
  watchdog 到期后设置停止标志，worker 在数据块之间检查并退出。`read` 超时设得比期限短，
  因此阻塞中的读取最多把期限拖后一个 `read` 超时的长度。
* `ns`：watchdog 到期后通过进度回调路径请求取消下载；`refresh_manifest` / `get_torrent`
  之前和下载结束后都会检查期限。

到期时该 cell 记为失败并以 `Error::Timeout` 文本（`timeout: cell exceeded ...s`）写入报告，
而不是一个偏低的速率。`Ctrl-C` 走同一条停止路径，但会保留已测得的 cell 结果。

## 依赖与构建

`nodestone-matrix` 使用工作区里的 `nodestone-core`（固定到 NodeStoneSDK 的提交，见
`Cargo.toml` 与 `.github/native-tag`）以及 `serde`、`serde_json`、`ureq`。不新增外部
服务或私有依赖。

构建需要先按根 [README](../README.md) 准备固定版本的 libtorrent 与 `NODESTONE_LIBTORRENT_PREFIX`；
完整的 Linux / Windows / macOS 命令见 `.github/workflows/ci.yml` 与 `release.yml`。示例：

```bash
export NODESTONE_LIBTORRENT_PREFIX=/path/to/libtorrent-install
export RUSTFLAGS="-L native=$NODESTONE_LIBTORRENT_PREFIX/lib -C link-arg=-Wl,-rpath,$NODESTONE_LIBTORRENT_PREFIX/lib"
cargo build --release
./target/release/nodestone matrix info
./target/release/nodestone matrix run minecraft-1.0-full \
  --engine plain --sources origin --max-files 2 --max-bytes 1048576 --timeout 30
```

Windows 使用 MSYS2 UCRT64 工具链，`cargo build` 的构建脚本会把 libtorrent、OpenSSL 与
MinGW 运行时 DLL 放进产物目录；Linux/macOS 的发布归档由 `release.yml` 收集非系统动态库
闭包放到 `nodestone` 旁边。

## 测试

`nodestone-matrix` 自带四类测试：矩阵形状 / 抽样 / 报告格式的集成测试（`tests/matrix.rs`），
引擎期限的本地 TCP 测试（`tests/timeout.rs`，不访问外网），矩阵日志测试
（`tests/logging.rs`，用本地 HTTP 服务验证 cell 事件、采样与 footer 字节数），以及
watchdog 单元测试（`src/watchdog.rs`）。`nodestone-cli` 的 `cli` 模块测试覆盖 `matrix`
的参数解析与 `--timeout` / `--stall-timeout` 帮助文本。
