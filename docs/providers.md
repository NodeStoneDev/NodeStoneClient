# Provider 配置

NodeStoneClient 按 NCP v0.12 的 provider 模型获取清单。一个 `Client` 可以同时服务多个
命名空间；每个命名空间恰有一个 provider，由一组根 URL 和一组 minisign 公钥描述。

## 默认行为

没有配置时使用 Compass 官方的四个 provider，每个命名空间一条，字段值相同：

| 字段 | 默认值 |
| --- | --- |
| `namespace` | `minecraft`、`modloader_fabric`、`modloader_forge`、`modloader_neoforge` |
| `urls` | `["https://compass.nodest.one"]` |
| `keys` | 官方 Compass minisign 公钥 `RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk` |
| `allow_legacy_signatures` | `false`（拒绝 legacy `Ed` 签名） |

查找顺序：

1. `--provider-config <FILE>`（全局选项，可写在子命令前或后）；
2. 环境变量 `NODESTONE_PROVIDER_CONFIG`（等价于上一项）；
3. 数据目录下的 `providers.json`（Windows 为 `%LOCALAPPDATA%\NodeStone\providers.json`，
   Unix 为 `$XDG_DATA_HOME/nodestone/providers.json` 或 `~/.local/share/nodestone/providers.json`，
   可用 `NODESTONE_DATA_DIR` 覆盖）；该文件存在时必须合法；
4. 以上都没有时使用内置的四个官方 provider（见上表）。

`nodestone version` 会打印最终生效的 provider 命名空间与根地址。

## 文件格式

```json
{
  "providers": [
    {
      "namespace": "minecraft",
      "urls": ["https://compass.nodest.one"]
    },
    {
      "namespace": "modloader_fabric",
      "urls": ["https://compass.nodest.one"],
      "keys": ["RWSDsxUzF3dwx5sVM6sxlIE1S2HzTJtaOtEOSKQiX6ArWc7u3hcDcaTk"],
      "allow_legacy_signatures": false
    },
    { "namespace": "modloader_forge", "urls": ["https://compass.nodest.one"] },
    { "namespace": "modloader_neoforge", "urls": ["https://compass.nodest.one"] }
  ]
}
```

字段：

* `providers`（必填，非空数组）：每个元素一个 provider。
* `namespace`（必填）：只接受 `minecraft`、`modloader_fabric`、`modloader_forge`、
  `modloader_neoforge`。不支持的长尾 modloader 版本不在 Client 范围内；基础命名空间
  清单里列出的种子（如安装器）可以正常下载 / 做种。
* `urls`（必填，非空字符串数组）：provider 根地址，即协议、主机（可带端口）和可选路径
  前缀（例如 `https://compass.nodest.one` 或 `https://mirror.example/api`）。只允许
  `http` / `https`，不允许凭据、query、fragment，不允许把 `/v012/.../latest.json`
  或 `/v012` 写进根地址——客户端会自行追加 `/v012/<namespace>/latest.json`。数组内
  重复 URL（忽略末尾 `/`）会被拒绝；按顺序尝试，签名验证失败的源会切换到下一个。
* `keys`（可选，非空字符串数组）：该命名空间的 minisign 公钥（base64 的
  `"Ed" + keynum + 公钥` 部分），缺省为官方 Compass 公钥。数组非空、每项非空且不重复；
  格式由 SDK 打开客户端时进一步校验。所有命名空间共用官方密钥时可以不写。
* `allow_legacy_signatures`（可选，默认 `false`）：是否接受 legacy `Ed`（非预哈希）
  模式的签名。NCP v0.12 默认拒绝，只有对接旧签名源时才应打开。

配置使用严格解析：未知字段、重复命名空间、空列表、不支持的命名空间都是错误，CLI
以退出码 `2` 结束并在 stderr 给出具体字段。

## 命名空间在命令里的体现

`list` 的表格与 `--json` 输出都带 `namespace` 字段，`--namespace <NAME>` 只列一个命名空间，TUI 的过滤框同样匹配命名空间。`download`、`seed` 按种子名或哈希解析，不需要指定命名空间。`daemon` 启动参数 `--seed`（可重复，`all` 表示清单里所有可做种种子）、`--auto-seed <预设>`（按预设入窗）与 `--namespace <NAME>`（只收窄 `--seed all` 的范围）都作用于本进程的做种规格，不写回 `settings.json`；auto-seed 只考虑与预设 `namespace` 相同的清单条目。现役原版种子名是 `minecraft-<版本>-release`（旧名 `*-full` 仍可用），modloader 种子名形如 `fabric-1.21.4-0.20.1`。

## 生效范围

配置对所有入口一致生效：`manifest`、`list`、`download`、`seed`、`status`、`remove`、
`daemon` 与 `matrix`（`list` / `files` / `run`）。`matrix` 使用同一组 provider 拉取并
验证清单，再用验证后的 `web_seed_mirrors` 给每个文件展开官方 URL 与镜像 URL。

provider 的 URL 模板变量（`${PROVIDER_URL}`、`${MANIFEST_URL}`、`${NAMESPACE}`、
`${REVISION}`）由 SDK 按 NCP §2.1 展开，Client 不重复实现。
