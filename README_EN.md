<p align="center">
  <img src="App.png" alt="Memory Cleaner Lite" width="128" />
</p>

# Memory Cleaner Lite

Windows tray-resident memory cleaner (Rust). Monitors physical/commit memory plus CPU and network, and requests reclamation via NT memory-management APIs. Settings live in the **tray context menu**. Most cleanup steps need administrator rights. MIT.

Binary `MemoryCleanerLite.exe`, config `%APPDATA%\MemoryCleanerLite\`.

## Features

- **One-shot cleanup**: tray left-click / global hotkey / second-instance wake
- **Cleanup areas**: working set, system file cache, modified page list, standby list (normal/low-priority mutually exclusive), combined pages, modified file cache
- **Automatic cleanup**: Windows low-memory notification + optional physical-usage threshold
- **Tray menu**: areas, auto-cleanup and threshold, run at startup, notifications, debug log, hotkey toggle, taskbar strip, language, open config folder
- **Taskbar strip**: 2×2 (↑/↓/CPU/RAM) left of the notification area
- **Global hotkey**: default `Ctrl+Alt+C` (toggle in menu; chord in `settings.toml`)
- **Single instance**: a second launch triggers cleanup on the running process
- **Config**: `%APPDATA%\MemoryCleanerLite\settings.toml`

## Build

```bash
just build          # clippy + release
cargo run --release
```

Artifact: `target/release/MemoryCleanerLite.exe`

## Settings

| Key | Type | Default | Notes |
|---|---|---|---|
| `run_at_startup` | bool | `false` | Highest-privilege logon task, tray only |
| `memory_areas` | u32 | `43` | Cleanup area bitmask |
| `show_optimization_notifications` | bool | `true` | Toast when cleanup finishes |
| `language` | string | `"auto"` | `auto` / `zh-TW` / `zh-CN` / `en` |
| `debug_logging` | bool | `false` | `App.log` beside the exe (≤ 2 MiB single file) |
| `cleanup_hotkey_enabled` | bool | `true` | Global hotkey on/off |
| `cleanup_hotkey` | string | `"Ctrl+Alt+C"` | Hotkey chord |
| `auto_cleanup_enabled` | bool | `true` | Automatic cleanup |
| `auto_cleanup_threshold` | u32 | `0` | Physical usage %; `0` = low-memory notify only |
| `show_taskbar_window` | bool | `true` | Taskbar metrics strip |
| `taskbar_font_point_size` | u32 | `10` | Taskbar font size in integer pt (5–72) |

- Each Windows user has a separate startup task triggered only by that user's sign-in. It has no time limit and can start and run on battery power. Only verified, enabled legacy tasks belonging to the current user are migrated. Deleted or disabled tasks are not restored.
- If all automatic cleanup steps fail, retries wait 30, 60, 120, 300, then 600 seconds, capped at 10 minutes. Manual cleanup is always available. Any successful step resets the backoff. Successful automatic cleanup also starts a separate 10-minute threshold cooldown.
- Metrics restart from a fresh baseline after sleep. Unavailable values display `—`. Logs exceeding 2 MiB retain about 1.5 MiB of recent complete lines.

Restart to apply manual edits. Tray changes update only the selected settings. Exiting does not rewrite the file. If parsing fails, the original file is kept and defaults are used until restart. Changes cannot be saved until the file is fixed.

Unrecognized keys are ignored on load and dropped on save. First run, missing keys, or a file without the standard comment header writes a full default set with bilingual comments for manual editing.

## Development

```bash
just format
just check
just test
```

See `AGENTS.md` and `docs/CHANGELOG.md`.
