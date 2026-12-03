# PENDING

待办与已知取舍，供后续迭代参考。只列**尚未完成**的条目；编号不重排，以免与历史讨论里的 P-N 引用错位。

## P-2 Linux 预编译产物（已接入）

已接入（`native-v0.1.1` 起）：

1. NodeStoneSDK 侧已发布 `nodestone-native-linux-x64.tar.gz`（`lib/` 下为自包含非 glibc `.so` 闭包，构建于 ubuntu-22.04 ⇒ glibc ≥ 2.35）。
2. `.github/workflows/release.yml` 增加 `linux` job（`ubuntu-22.04`，target `x86_64-unknown-linux-gnu`），打包 `nodestone-<ver>-linux-x64.tar.gz`（含二进制 + `.so` 闭包 + SONAME 符号链接 + 头文件 + README；`ca-bundle.crt` 自 SDK 0.2.0 起为可选）。
3. `build.rs` 的 Linux 分支链接 `sdk/lib/libnodestone.so`，并把 `sdk/lib` 里的 `.so` 闭包按目录枚举复制到目标目录（不按库名白名单）。`crates/nodestone-cli/build.rs` 给二进制注入 `$ORIGIN` 的 `DT_RPATH`（`-Wl,--disable-new-dtags` 保证传递依赖生效），因此把 `.so` 闭包放二进制同目录即可直接运行。

遗留注意：原生包里的闭包 `.so` 只带版本化文件名（如 `libcurl.so.4.7.0`，SONAME 为 `libcurl.so.4`），包内没有对应 SONAME 符号链接；`release.yml` 打包时已用 Python 按 DT_SONAME 自动补建。（0.2.0 起闭包只剩 Boost/OpenSSL/sqlite 那几个，机制不变。）

## P-4 常驻服务化

`daemon` 目前是前台进程。后续可加系统服务集成（Windows Service / systemd）以及 Status/控制接口，为 Desktop / WebUI 提供 RPC。
