# 更新日志

本文件记录 **Memory Cleaner Lite** 的版本更新，格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

**编写约定**（详见 `AGENTS.md`）：每个版本只记录相对上一 tag 的最终差异。

## [Unreleased]

### 修复

- 低内存请求不再因短暂缓解或上一轮清理完成而丢失。提交内存读数不可用时仍显示物理内存并检查清理阈值。
- 改善任务栏指标条在混合缩放屏幕上的定位，避免查询天气组件或关闭热键时阻塞托盘。
- 修复开始菜单快捷方式的通知标识，按用户隔离登录自启任务。
- 挂载点较多时仍能枚举卷，同一卷的多个路径只刷写一次。损坏的日志仍受大小限制。

## [1.2.0] - 2026-12-25

### 新增

- 支持繁体中文（`zh-TW`）。跟随系统时，台湾、香港和澳门的中文界面自动使用繁体。
- 托盘右键菜单顶部显示当前版本号，Windows 禁用通知时在菜单中提示。

### 变更

- 清理成功通知优先显示释放量和内存占用变化，部分失败时仍列出失败项。
- 减小单文件程序体积，托盘图标和任务栏字体仍内置，无需安装额外资源。

### 修复

- 保留运行期间手改的配置；配置解析失败时不再用默认值覆盖原文件。
- 自动清理全部失败时，重试间隔从 30 秒逐步延长至 10 分钟，不影响手动清理。修改阈值后重新计数，不重复触发同一次低内存通知。
- 自启任务不再受运行时长和电池供电限制，已启用的旧任务自动更新。
- 资源管理器重启后自动恢复任务栏指标条；菜单关闭后只显示最新采样，休眠恢复后重新计算 CPU 与网速。
- 低内存监控意外停止或 CPU、网速采样初始化失败时自动重试。日志超过 2 MiB 后保留最近约 1.5 MiB。
- 热键注册失败时托盘不再显示已启用；指标线程启动失败时仍定时刷新。
- 修复裁剪含中文的日志、读取超长 `APPDATA` 路径时可能发生的崩溃。

## [1.1.0] - 2026-11-22

### 变更

- **自动清理**：默认开启（`auto_cleanup_enabled = true`；阈值仍为 0 时仅低内存通知）。

### 新增

- **配置**：首次运行、缺键或无标准注释头时写入带**中英注释**的完整 `settings.toml`。`taskbar_font_point_size`（**整数 pt**，默认 **10**，范围 **5–72**，`-MulDiv(pt,dpi,72)`）可调任务栏字体。

### 修复

- **空闲主循环**：`MsgWaitForMultipleObjectsEx` + 命令唤醒事件，去掉 16ms 空转；任务栏几何 2s 节流；阈值关闭时 30s 轮询。
- **任务栏指标条**：避让 Win11 右侧天气/小组件板（UIA `WidgetsButton` + `TaskbarDa` 回退）；收紧贴通知区定位，降低遮挡系统托盘。

## [1.0.0] - 2026-11-17

首个版本。

### 新增

- **托盘设置菜单**：右键切换清理区域、自动清理与阈值、开机自启、通知、调试日志、全局热键开关、任务栏窗口与语言；打开配置目录。左键一键清理。
- **任务栏窗口**：通知区左侧 2×2（↑/↓/CPU/RAM）；`SetParent` 嵌任务栏，失败则 `TOPMOST`；`UpdateLayeredWindow` 整帧提交。`show_taskbar_window`。
- **CPU 与网速**：托盘提示与任务栏条；`sysinfo` 约 1s 采样；环回/隧道不计入网速。
- **调试日志**：可选 `App.log`（exe 旁，单文件 ≤ 2 MiB）。
- **产品身份**：`MemoryCleanerLite.exe`、`%APPDATA%\MemoryCleanerLite`、独立互斥体/自启任务/AUMID。发版 tag 可用 `v1.0.0-lite`。

---

# Changelog

**Memory Cleaner Lite**. Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Fixed

- Keep pending low-memory requests across brief recoveries and late cleanup results. Physical memory readings and threshold checks remain available when commit sampling fails.
- Improve taskbar placement on displays with different scaling and keep the tray responsive during widget searches and hotkey shutdown.
- Repair notification IDs on Start menu shortcuts and isolate startup tasks by Windows user.
- Handle large mount point lists and flush each volume only once across multiple paths. Corrupt logs still respect the size limit.

## [1.2.0] - 2026-12-25

### Added

- Added Traditional Chinese (`zh-TW`). Automatic language selection uses it for Chinese Windows interfaces in Taiwan, Hong Kong and Macao.
- Show the current version at the top of the tray menu and indicate when Windows blocks notifications.

### Changed

- Successful cleanup notifications highlight memory freed and the change in usage. Partial failures still list the affected items.
- Reduced the size of the standalone executable while keeping tray icons and the taskbar font embedded.

### Fixed

- Preserve manual settings edits while running and keep malformed configuration files intact.
- Back off failed automatic cleanups from 30 seconds to 10 minutes without blocking manual cleanup. Changing the threshold resets consecutive readings without retriggering the same low-memory notification.
- Remove runtime and battery restrictions from new and existing enabled logon tasks.
- Restore the metrics strip after Explorer restarts, keep only the latest sample while menus are open, and reset CPU and network baselines after sleep.
- Retry failed low-memory monitoring and CPU or network initialization. Trim logs over 2 MiB to about 1.5 MiB.
- Leave unavailable hotkeys unchecked and keep refreshing metrics if the sampling thread fails to start.
- Prevent crashes when trimming multibyte log entries or reading a long `APPDATA` path.

## [1.1.0] - 2026-11-22

### Changed

- **Auto-cleanup**: enabled by default (`auto_cleanup_enabled = true`; threshold 0 = low-memory notify only).

### Added

- **Settings**: first run, missing keys, or no standard comment header writes a full `settings.toml` with **bilingual comments**. `taskbar_font_point_size` (**integer pt**, default **10**, range **5–72**, `-MulDiv(pt,dpi,72)`) controls the taskbar strip font.

### Fixed

- **Idle loop**: `MsgWaitForMultipleObjectsEx` + command wake event (no 16ms spin); taskbar geometry recheck every 2s; 30s threshold poll when disabled.
- **Taskbar strip**: avoid Win11 right-side weather/widgets board (UIA `WidgetsButton` + `TaskbarDa` fallback); tighter notify-edge placement to reduce tray occlusion.

## [1.0.0] - 2026-11-17

Initial release.

### Added

- **Tray settings menu**: areas, auto-cleanup/threshold, startup, notifications, debug log, hotkey toggle, taskbar strip, language, open config folder. Left-click runs cleanup.
- **Taskbar strip**: 2×2 ↑/↓/CPU/RAM; `SetParent` / `TOPMOST`; atomic `UpdateLayeredWindow`. `show_taskbar_window`.
- **CPU and network**: tooltip + strip via `sysinfo` (~1s); loopback/tunnels excluded from rates.
- **Debug log**: optional `App.log` beside exe (≤ 2 MiB single file).
- **Product identity**: `MemoryCleanerLite.exe`, `%APPDATA%\MemoryCleanerLite`, separate mutex / startup task / AUMID. Release tag may be `v1.0.0-lite`.

[Unreleased]: https://github.com/Y-ASLant/MemoryCleaner/compare/v1.2.0-lite...HEAD
[1.2.0]: https://github.com/Y-ASLant/MemoryCleaner/releases/tag/v1.2.0-lite
[1.1.0]: https://github.com/Y-ASLant/MemoryCleaner/releases/tag/v1.1.0-lite
[1.0.0]: https://github.com/Y-ASLant/MemoryCleaner/releases/tag/v1.0.0-lite
