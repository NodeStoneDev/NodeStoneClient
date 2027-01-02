# NodeStone Client daemon 架构

状态：0.6.0 已按本文实现（2027-01-02 对照代码核对），`0.6.0-pre.1` 已发布预发布版。本文是 daemon 化改造的依据，替代旧的「每个命令各自 `Client::open`」模型；§9 的迁移步骤已全部完成，保留作记录。

## 1. 模型

一个数据目录对应一个 daemon。daemon 是**唯一**打开 `nodestone_core::Client` 的进程，也是唯一持有 libtorrent session、唯一写 `settings.json` / `catalog.json` / SDK 缓存目录的进程。`nodestone` 的 CLI、TUI 以及内嵌 WebUI 都只是连上它的前端：通过本机回环 HTTP 发请求、订阅事件，它们自己不创建 SDK 客户端。

daemon 里的东西分两类：

- **任务（Task）**：有生命周期的执行动作（download、refresh manifest、matrix）。有进度、可取消、有终态。
- **资源（Resource）**：持久运行状态（做种集、设置、catalog、统计）。没有终态。

**生命周期规则**：

- CLI 的短任务（download、matrix）会确保 daemon 存在（没有就自动拉起），任务结束后若没有任何客户端连接、没有运行中任务、没有做种 → daemon 在一个宽限期（默认 10 秒）后退出。
- `seed` 把种子加入做种集，是持久工作；CLI 退出后 daemon 继续做种。
- `remove` 后做种集清空且无人连接 → 同样在宽限期后退出。
- `nodestone daemon`（无子命令）是前台常驻调试入口，**不被空闲退出**。
- 已有常驻 daemon 时，短任务直接走它，不再另起。
- daemon 每次启动后**不会自动恢复**上次的做种集：只有被明确要求（启动参数 `--seed`、API `seed.add`、auto-seed 规则）的种子才开始做种。

## 2. 进程与连接

- 单实例：`<data-dir>/run/daemon.json` 是运行信息（`pid`、`port`、`token`、`protocol`、`version`、`started_unix`）。CLI 读它并以 `hello` 验证；假死（端口不可连）则视为陈旧并清理。启动时用排他锁 `<data-dir>/run/daemon.lock` 保证只有一个 daemon。
- 监听 `127.0.0.1:<随机端口>`，启动器读取 `daemon.json` 得知端口与 token。文件仅当前用户可读。
- 鉴权：所有 `/api/*` 请求需 `Authorization: Bearer <token>`，SSE 用 `?token=`。token 每次启动随机生成。
- 连接租约（lease）：客户端进程生成一个 `client_id`（随机 hex）并随每个请求带上（`X-NodeStone-Client` 头）。daemon 记住每个 client 的 SSE 订阅。当某个 client 的 SSE 全部断开，它提交的未完成任务全部取消（等同 Ctrl-C）；对做种集、设置的修改不回滚。不提供 `--detach`。
- 服务生命周期命令：`nodestone daemon start|stop|restart|status|reload`。`reload` 重新读取 `settings.json` 并把可热生效项下发给 SDK；需要重建 Client 的项返回「需重启」。

## 3. 传输与协议

- 单入口 `POST /api/rpc`，请求体 `{"id": 1, "method": "task.submit", "params": {...}}`；响应 `{"id": 1, "result": ...}` 或 `{"id": 1, "error": {"code": "...", "message": "..."}}`。
- 事件：`GET /api/events?since=<seq>&token=...`，`text/event-stream`。每条事件 `id: <seq>\nevent: <topic>\ndata: <json>\n\n`。`seq` 单调递增，daemon 在内存里保留最近 1000 条环形缓冲，`since` 可重放；超出范围返回 `resync` 事件，让客户端重新 `GET /api/snapshot`。
- 快照：`GET /api/snapshot` 一次拿全量状态（daemon、manifest listings、seeds、tasks、settings、stats、catalog）。
- 协议版本 `protocol: 1`，在 `hello` 的 `result.protocol` 给出；不匹配时客户端报错并提示重启 daemon。

### 方法

| 组 | 方法 | 说明 |
|---|---|---|
| daemon | `hello` | 返回协议版本、daemon 版本、pid、状态（`starting`/`ready`） |
| daemon | `status` | 同快照的摘要 |
| daemon | `shutdown` | 停止 daemon（停止接收新任务、停种、释放锁）→ `{stopping: true}` |
| daemon | `reload` | 重读设置并热应用 → `{reloaded: true}` |
| manifest | `manifest.list` | 返回缓存的清单（`{revision, torrents: TorrentListing[]}`），`refresh: true` 时先刷新 |
| manifest | `manifest.refresh` | 等同 `task.submit{kind:"refresh"}`，返回任务提交结果 |
| torrent | `torrent.detail` | `{hash_or_name}` → `{meta, local_path}` |
| task | `task.submit` | `{kind, params}` → `{id, merged}`；`kind` ∈ `download` / `refresh` / `matrix` |
| task | `task.list` | 任务列表（最近 50 个，运行中的一并保留） |
| task | `task.get` | `{id}` → 任务详情 |
| task | `task.cancel` | `{id}` → 未终态为 `{id, cancelling: true}`，已终态返回 `{id, status}` |
| seed | `seed.list` | `{seeds: SeedView[]}`（做种集与实时状态） |
| seed | `seed.add` | `{name_or_hash}`；文件已就绪 → `{hash, name, state, already}`，缺文件 → `{hash, name, state: "downloading", task: id}` |
| seed | `seed.remove` | `{hash}`（也接受 `name_or_hash`）→ `{hash, name}`；不在做种集时报 `not_found` |
| seed | `seed.pause` / `seed.resume` | `{hash}` → `{hash, paused}` / `{hash, resumed}` |
| catalog | `catalog.list` | `{catalog: CatalogEntry[]}`（已知的本地种子，来自 catalog.json，启动时扫描 downloads/） |
| settings | `settings.get` | `{settings, auto_seed, daemon}`：热生效项 + 预设 + 需重启的只读 `daemon` 段 |
| settings | `settings.patch` | 部分设置热生效并落盘，返回新的 settings 视图；带 `daemon` 字段时以 `restart_required` 错误拒绝 |
| stats | `stats.get` | `{current, history}`（当前统计与近 1 小时环形缓冲） |
| autoseed | `autoseed.evaluate` | 立刻按当前 active 预设评估一次 → `{evaluated: true}` |
| autoseed | `autoseed.presets` | 读取 `auto_seed` 段（写入走 `settings.patch`） |
| matrix | `matrix.corpus` | `{torrent, limit}` → `{files, lines}`（矩阵语料与源映射文本） |

`task.submit` 的 `params`：`download` 为 `DownloadParams`（`name`、`hash`、`meta_only`、`report`、`web_seed_connections`、`peers`、`web_seeds`、`log_default`、`log_path`，另有内部字段 `seed_after`、`seed_source`、`label`）；`matrix` 为 `{work_dir, run}`（`run` 即 `nodestone matrix run` 的参数）；`refresh` 无参数。

错误码：`invalid_argument`、`not_found`、`unavailable`、`internal`、`restart_required`、`unauthorized`、`unknown_method`。

### 事件

| topic | 数据 |
|---|---|
| `task.queued` | `{id, kind, label}` |
| `task.running` | `{id, kind}` |
| `task.progress` | `{id, phase, files_done, files_total, bytes_done, bytes_total, rate, line}`，合并限频（约 90ms 一条） |
| `task.finished` | `{id, status, result, error, lines}`，`status` ∈ `done` / `failed` / `cancelled`，必达 |
| `seed.status` | 每秒一次 `{seeds: [...]}`（做种集与实时状态快照） |
| `stats.tick` | `{t_unix, up_rate, down_rate, num_peers, uploaded_today, remaining_daily_upload}` |
| `manifest.updated` | `{revision, count}` |
| `resync` | `{reason}`，客户端需重新取快照 |

SSE 连接可用 `client=<id>` 查询参数或 `X-NodeStone-Client` 头标识客户端（缺省 `anonymous`），客户端租约（lease）按这个 id 计数。

## 4. daemon 内部

- 一个以 `std::sync::Mutex<Core>` 保护的状态（任务表、做种集、catalog、设置、事件环形缓冲、订阅者队列、统计）。SDK 的阻塞调用跑在各自的 `std::thread` 里，持锁时间只用于读写快照，不跨 SDK 调用。
- **一个 `Client` 贯穿 daemon 生命周期**（一个 libtorrent session）：下载任务与做种共享 session，下载完成后同一 session 直接做种。`matrix` 任务在它自己的 work-dir 里自建 Client（沿用现在的做法），不进主 session。
- **SDK 引擎操作串行化**（`Shared::client_gate`）：因为整个 daemon 只有一个 SDK Client / 一个 libtorrent session，所有进引擎的操作（download 任务、refresh、`seed.add`/做种、auto-seed 评估）都要先拿到 `client_gate` 再调用 SDK。并发 add 同一个 torrent hash 会被引擎拒绝（`duplicate torrent: torrent is already added`），两个任务还会并发写同一个目标文件；加门之前实测三任务并发下载失败数千文件。门内的操作一次只有一个，其余在门外等待：任务一提交就是 `queued` → 线程起来后 `running`，但在拿到门之前进度不推进，要等前一个把门放开才开始下载。
- **排队任务的取消**：等待门用的是 `client_gate_cancellable`（每 20ms 轮询 + 检查取消旗标），所以 `task.cancel` 能取消还在排队的任务，结果仍以 `cancelled` 结束。
- **下载与做种叠加**：做种与下载共享同一个 session，下载期间临时挂起与下载目标共享 torrent 的种子并随后（含失败/取消路径）按原 source 恢复，否则引擎会以 duplicate torrent 拒绝这次下载。
- **后台循环不阻塞**：refresh 循环里的 auto-seed 评估用 `try_client_gate`，有下载持门时本轮跳过评估，下一轮再来，保证刷新循环本身继续走。
- 启动顺序：拿锁 → 读设置 → 绑定端口 → 写 `daemon.json` → 打开 Client → 启动后台 ticker（统计/auto-seed/空闲退出）→ 接受请求。Client 尚未就绪时 `status` 返回 `starting`。
- 调度：任务按资源键限制并发（`download:<torrent hash>`、`refresh`、`matrix:<work_dir>`）；同键已有活动任务时新提交直接合并进去并返回 `merged: true`，`refresh` 单飞。每个任务有取消旗标（`CancelHandle`）。
- 取消：`task.cancel` 或客户端全部 SSE 断开触发取消，任务以 `cancelled`（退出码 130）结束；`shutdown` 先置 `stopping` 拒绝新任务，停掉后台循环、清空做种集，再 `Client::shutdown`。
- 任务列表：`task.list` 与快照只保留最近 50 个，内部最多留 60 条（先清已终态的）。
- 统计：每 1 秒采样 `seed_status()` 汇总上传/下载速率、peer 数、`uploaded_today`、`remaining_daily_upload`；在内存环形缓冲保留 3600 点；`stats.tick` 事件同频率。不自建历史数据库。

## 5. 设置与启动参数

- `settings.json`（daemon 独占写）保存**偏好**：`logging.enabled`、并发与速率、上传策略、auto-seed 预设与 active 列表。`settings.patch` 热生效并写回。
- 启动参数是**本次进程的规格**，不写回 `settings.json`：`--seed NAME`（可重复，`all` 为清单里所有可做种种子）、`--upload-rate`（覆盖内存里的 `upload.rate_limit`）、`--auto-seed PRESET`（追加到内存里的 `active`）、`--namespace`（只收窄 `--seed all`）、`--refresh-interval`（默认 300 秒）；不带就用 `settings.json`。启动时打印生效配置。
- 这些启动参数是 clap 的 global 参数，写在子命令前后都行：`nodestone daemon start --seed X --auto-seed default --refresh-interval 30` 与 `nodestone daemon --seed X start` 等价，`daemon restart --seed X` 同样接受。
- 需要重启（重建 Client）的项：数据目录、`cache-dir`/`download-dir`、代理、provider、监听端口、`session_state_path`、`extra_trackers`（SDK `set_options` 标为 immutable）。`settings.get` 把它们作为只读的 `daemon` 段展示，`settings.patch` 带 `daemon` 字段时以 `restart_required` 拒绝；未知字段与错误类型同样被拒绝（设置结构 `deny_unknown_fields`）。

热生效项（`settings.get` 的 `settings`）：

| 字段 | 对应 SDK |
|---|---|
| `upload.rate_limit` / `upload.daily_limit` | `UploadLimits` |
| `upload.policy.*` | `UploadPolicy` |
| `network.download_rate_limit` | `download_rate_limit` |
| `network.peers_enabled` / `web_seeds_enabled` / `trackers_enabled` | 对应 setter |
| `network.max_web_seed_connections` | `set_options` |
| `network.max_parallel_torrents` | `set_options` |
| `network.dht` / `lsd` | `enable_dht` / `enable_lsd` |
| `network.stall_timeout_seconds` | `stall_timeout_seconds` |
| `logging.enabled` | 只影响后续任务是否写诊断日志 |

## 6. 做种集与 auto-seed

- 做种集只在运行期存在：`seed.add`（或启动参数 `--seed`）→ `client.seed_torrent(torrent_file, content_path=download_dir)`。`seed.list` 的状态来自 `seed_status()`。
- `--seed all`：对清单里所有可做种（非 raw_file）的种子执行加入（若本地缺文件且未禁用下载，先下载）。
- **auto-seed**：`settings.auto_seed.presets.<name> = { "namespace": "minecraft", "stable_only": true, "max_total_bytes": 429496729600, "auto_download": true, "auto_delete": false }`；`settings.auto_seed.active = ["default"]` 或启动参数 `--auto-seed default`。WebUI 可现场编辑预设并激活。
- 评估时机：启动后、每轮 manifest 刷新后、`autoseed.evaluate`。
- 选择规则：只考虑 `namespace == preset.namespace` 且 `delivery_kind != "raw_file"` 的条目（按条目的 `namespace` 字段归属，不按名称前缀猜）。命名空间前缀由 `namespace_prefix` 给出：`minecraft` → `minecraft`，`modloader_fabric` / `modloader_forge` / `modloader_neoforge` → `fabric` / `forge` / `neoforge`。版本段由 `version_of` 取：去掉 `<前缀>-` 前缀，再去掉 `-release` 或旧的 `-full` 后缀。现役原版种子名是 `minecraft-<version>-release`（如 `minecraft-26.4-release`），旧名 `minecraft-<version>-full` 仍被接受；modloader 种子名是 `<loader>-<mc 版本>-<loader 版本>`，例如 `fabric-1.21.4-0.20.1`（版本段 `1.21.4-0.20.1`）、`neoforge-26.3-26.3.0.122`。
- `stable_only`：版本段按 `-` 分段后每段都必须非空且只含数字与 `.`（`is_stable_version`），所以 `1.21.4`、`1.21.4-0.20.1` 通过，`1.21.4-pre1`、`0.20.2-beta`、`minecraft-snapshots-2026Q4`、`minecraft-legacy-2009Q2` 被排除。
- 排序与累加：版本段按 `-` 与 `.` 分段做数值比较，从新到旧，同版本再比名称；依次加入并累加 `total_size`（`max_total_bytes` 为 0 表示不设上限），下一个会超过上限就停止（数量不限）。体积依次取自 catalog entry 的 `total_size`、大小缓存、torrent 元数据，取不到按 0 计。本地已有该种子（catalog 有且文件存在）直接使用不重新下载。
- 轮换：每轮重新评估。新入窗的种子：本地有就直接做种；没有且 `auto_download` 为真 → 提交 `download` 任务（`source: "auto-seed:<preset>"`；该 torrent 已有下载任务时跳过），下载完成后自动加入做种。被挤出窗口且来源是 auto-seed 的种子停止做种并移出做种集。
- `auto_delete`：只处理由 auto-seed 自己下载的条目（catalog entry `source == "auto-seed"` 且 `present` 为真）。按 entry 的 `files`（相对 `content_path` 的 rel_path 列表，形如 `<host>/...`）逐个删文件；每条路径先解析到 `download_dir` 之内（绝对路径与 `..` 一律拒绝），删完后把因此变空的目录逐级清理，停在 `download_dir` 且不删它本身。全部删除成功后把 entry 置 `present = false` 并写回 `catalog.json`；有文件删不掉时保留 `present` 并打印警告。手动 `seed.add` 的条目 `source == "seed"`，不会被删。
- 手动 `seed.remove` 掉的种子在当前进程内记入 exclude，本进程不再被 auto-seed 加回（重启后重新按规则评估）。

## 7. catalog

`<data-dir>/catalog.json` 记录事实（不是意图）：`{ hash: { hash, name, namespace, total_size, content_path, source: "download"|"seed"|"auto-seed"|"scan", first_seen, last_seen, present, files: ["<host>/..."] } }`。`files` 是相对 `content_path` 的 rel_path 列表，`auto_delete` 按它删文件。

- 下载成功、做种成功、auto-seed 加入时 upsert。
- daemon 启动时扫描 `download_dir` 下与清单名称匹配的目录，补登记缺失条目（只列出，不自动做种）。
- `catalog.list` 给 WebUI / TUI 的「已有种子」列表。

## 8. CLI / TUI / WebUI 的归属

| 现有命令 | 新模型 |
|---|---|
| download / matrix | 提交 daemon 任务，跟随事件渲染 |
| seed / remove / status | seed.add / seed.remove / seed.list |
| manifest / list | manifest.list（可带 refresh） |
| daemon | 前台常驻 + start / stop / restart / status / reload |
| tui / ui | daemon 客户端 |
| log on\|off | settings.patch logging.enabled |
| log inspect / version / completion | 本地，不连 daemon |

TUI：保留现有 `App` 状态机，数据来源换成 daemon 的 `snapshot` 与事件订阅；`:download`、`:seed` 走 RPC；删除 `run_job` 里的 `Client::open`。

WebUI：daemon 内嵌的静态页（编译进二进制），只绑回环；访问 `http://127.0.0.1:<port>/?token=<token>`，页面把 token 存下后调用 API。页面：Dashboard（速率/流量/额度/统计图）、Torrents（清单、做种集、catalog、seed/pause/remove）、Tasks（任务列表与进度、取消）、Settings（热生效项 + 只读需重启项）、Auto-seed（预设编辑与激活）。无账号体系、无远程访问。

## 9. 迁移步骤（全部已完成）

1. `proto` 消息类型 + daemon HTTP 服务器/客户端 + 锁/端口/daemon.json + `hello`/`status`/`snapshot`。
2. `download` / `refresh` / `list` 任务化，CLI 走 HTTP。
3. 做种集资源 + `seed` CLI 迁移 + 空闲退出。
4. TUI 迁移。
5. settings / stats / `daemon start|stop|reload`。
6. WebUI。
7. auto-seed、catalog。

验收：单元测试（版本选择、预设解析、设置合并、事件环形缓冲）+ 集成测试（真起 daemon：本地 HTTP provider 的下载、取消、断开取消、并发合并、做种、空闲退出、auto-seed 轮换与自动删文件），`cargo fmt`、`clippy -D warnings`、`cargo test --workspace --offline`。

现状：`crates/nodestone-cli/tests/daemon_e2e.rs` 已补上上述集成测试（真起 daemon 子进程 + 本地 HTTP provider + 本地签名清单），覆盖 direct_file 下载与 shutdown、`task.cancel`、慢速直链下载的取消与 SSE 断开取消、重复提交合并、torrent 经 `web_seed_mirrors` 下载并做种与 `seed.remove`、未知名字 `not_found`、ephemeral 空闲退出、auto-seed 跨 revision 轮换并自动删文件、401 鉴权。
