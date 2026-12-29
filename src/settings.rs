use crate::optimize::MemoryAreas;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
#[cfg(windows)]
use windows::core::PCWSTR;

const REMOVED_REGISTRY_CACHE_BIT: u32 = 1 << 7;
pub const MAX_CLEANUP_HISTORY_ENTRIES: usize = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupHistorySource {
    Manual,
    LowMemoryNotification,
    Threshold,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupHistoryEntry {
    pub completed_at_unix_secs: u64,
    pub source: CleanupHistorySource,
    pub selected_areas: u32,
    pub completed_count: u32,
    pub failed_count: u32,
    pub duration_millis: u64,
    pub memory_load_before: u32,
    pub memory_load_after: u32,
    pub available_before: u64,
    pub available_after: u64,
    #[serde(default)]
    pub failure_details: Vec<String>,
    #[serde(default = "default_memory_sample_available")]
    pub memory_sample_available: bool,
}

fn default_memory_sample_available() -> bool {
    true
}

impl CleanupHistoryEntry {
    // 字段是一次清理结果的扁平快照；构建器只会换个参数名。
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        source: CleanupHistorySource,
        selected_areas: u32,
        completed_count: u32,
        failed_count: u32,
        duration_millis: u64,
        memory_load_before: u32,
        memory_load_after: u32,
        available_before: u64,
        available_after: u64,
    ) -> Self {
        Self {
            completed_at_unix_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            source,
            selected_areas,
            completed_count,
            failed_count,
            duration_millis,
            memory_load_before,
            memory_load_after,
            available_before,
            available_after,
            failure_details: Vec::new(),
            memory_sample_available: true,
        }
    }
}

/// 只在加载成功后建立。防抖快照和主窗口共享上次成功提交的应用值，不含磁盘合并结果。
#[doc(hidden)]
#[derive(Debug, Default, Clone)]
pub struct SaveBaseline(Option<Arc<Mutex<Settings>>>);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 加载失败后禁止覆盖原文件及修改登录任务。
    #[serde(skip)]
    pub load_error: Option<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub save_baseline: SaveBaseline,
    pub always_on_top: bool,
    /// 经最高权限登录任务静默启动到通知区域。
    pub run_at_startup: bool,
    pub close_to_notification_area: bool,
    pub memory_areas: u32,
    /// 内存清理完成时弹出 Windows 通知。
    pub show_optimization_notifications: bool,
    /// 界面语言："auto"、"zh-CN"、"zh-TW" 或 "en"。
    pub language: String,
    /// 将调试输出写入可执行文件旁的 `App.log`。
    pub debug_logging: bool,
    /// 通过 `RegisterHotKey` 启用全局清理热键。
    pub cleanup_hotkey_enabled: bool,
    /// 热键组合，如 `Ctrl+Alt+C`。空字符串表示不注册。
    pub cleanup_hotkey: String,
    /// 工作集清理排除的进程基名（小写、无 `.exe`）。
    pub excluded_processes: Vec<String>,
    /// Windows 报告物理内存不足时启用清理。
    pub auto_cleanup_enabled: bool,
    /// 触发自动清理的物理内存占用百分比（0–100）。
    /// `0` 关闭阈值触发。
    pub auto_cleanup_threshold: u32,
    /// 最近清理结果，最新一条在末尾。
    pub cleanup_history: Vec<CleanupHistoryEntry>,
}

// 保存时保留其他版本添加的顶层配置，不把它们带进常驻的应用快照。
#[derive(Serialize, Deserialize)]
struct SettingsDocument {
    #[serde(flatten)]
    settings: Settings,
    #[serde(flatten)]
    extra: toml::Table,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            load_error: None,
            save_baseline: SaveBaseline::default(),
            always_on_top: false,
            run_at_startup: false,
            close_to_notification_area: true,
            show_optimization_notifications: true,
            memory_areas: MemoryAreas::DEFAULT.bits(),
            language: "auto".into(),
            debug_logging: false,
            cleanup_hotkey_enabled: true,
            cleanup_hotkey: crate::win32::hotkey::HotkeyBinding::DEFAULT_CLEANUP.into(),
            excluded_processes: Vec::new(),
            auto_cleanup_enabled: false,
            auto_cleanup_threshold: 0,
            cleanup_history: Vec::new(),
        }
    }
}

impl Settings {
    #[cfg(windows)]
    fn replace_config_file(tmp: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
        let tmp_w: Vec<u16> = tmp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dest_w: Vec<u16> = dest
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            MoveFileExW(
                PCWSTR(tmp_w.as_ptr()),
                PCWSTR(dest_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
        }
        .map_err(std::io::Error::other)
    }

    #[cfg(not(windows))]
    fn replace_config_file(tmp: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
        std::fs::rename(tmp, dest)
    }

    fn config_dir() -> PathBuf {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("MemoryCleaner")
    }

    fn config_path() -> PathBuf {
        Self::config_dir().join("settings.toml")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    fn load_from(path: &Path) -> Self {
        let mut settings = match Self::read_config::<Self>(path) {
            Ok(Some((_, settings))) => settings,
            Ok(None) => Self::default(),
            Err(error) => {
                crate::log_msg(&format!("[settings] cannot load {error}"));
                return Self {
                    load_error: Some(error.to_string()),
                    ..Self::default()
                };
            }
        };
        settings.normalize();
        settings.save_baseline.0 = Some(Arc::new(Mutex::new(settings.clone())));
        settings
    }

    fn read_text(path: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("{} ({error})", path.display()),
            )),
        }
    }

    fn read_config<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<(String, T)>> {
        let Some(raw) = Self::read_text(path)? else {
            return Ok(None);
        };
        // TOML 允许空文档；不能把只剩 BOM、空白或注释的文件当作首次运行。
        let content = raw.trim_start_matches('\u{feff}');
        if content.lines().all(|line| {
            let line = line.trim();
            line.is_empty() || line.starts_with('#')
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}:1:1", path.display()),
            ));
        }
        let settings = toml::from_str(content).map_err(|error| {
            // 日志和界面只显示位置，不泄露配置内容。
            let mut detail = path.display().to_string();
            if let Some(prefix) = error.span().and_then(|span| content.get(..span.start)) {
                let line = prefix.matches('\n').count() + 1;
                let column = prefix
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    + 1;
                detail.push_str(&format!(":{line}:{column}"));
            }
            io::Error::new(io::ErrorKind::InvalidData, detail)
        })?;
        Ok(Some((raw, settings)))
    }

    fn normalize(&mut self) {
        self.normalize_memory_areas();
        self.normalize_language();
        self.normalize_cleanup_hotkey();
        self.normalize_excluded_processes();
        self.normalize_auto_cleanup();
        self.normalize_cleanup_history();
    }

    fn normalize_language(&mut self) {
        if !matches!(self.language.as_str(), "auto" | "zh-CN" | "zh-TW" | "en") {
            self.language = "auto".into();
        }
    }

    /// 将自动清理阈值钳到合法占用百分比范围。
    fn normalize_auto_cleanup(&mut self) {
        self.auto_cleanup_threshold = self.auto_cleanup_threshold.min(100);
    }

    fn normalize_cleanup_history(&mut self) {
        if self.cleanup_history.len() > MAX_CLEANUP_HISTORY_ENTRIES {
            let retained_from = self.cleanup_history.len() - MAX_CLEANUP_HISTORY_ENTRIES;
            self.cleanup_history.drain(..retained_from);
        }
    }

    fn normalize_cleanup_hotkey(&mut self) {
        if !self.cleanup_hotkey_enabled {
            return;
        }
        if crate::win32::hotkey::HotkeyBinding::parse(&self.cleanup_hotkey).is_none() {
            self.cleanup_hotkey = crate::win32::hotkey::HotkeyBinding::DEFAULT_CLEANUP.into();
        }
    }

    fn normalize_memory_areas(&mut self) {
        self.memory_areas &= !REMOVED_REGISTRY_CACHE_BIT;
        let known_areas = MemoryAreas::from_bits_truncate(self.memory_areas);
        if known_areas.contains(MemoryAreas::STANDBY_LIST)
            && known_areas.contains(MemoryAreas::STANDBY_LIST_LOW_PRIORITY)
        {
            self.memory_areas &= !MemoryAreas::STANDBY_LIST_LOW_PRIORITY.bits();
        }
    }

    fn normalize_excluded_processes(&mut self) {
        let mut normalized: Vec<String> = self
            .excluded_processes
            .iter()
            .map(|name| crate::win32::process::normalize_process_name(name))
            .filter(|name| !name.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        self.excluded_processes = normalized;
    }

    #[cfg(test)]
    pub(crate) fn from_toml(content: &str) -> Self {
        let mut settings: Settings = toml::from_str(content).expect("valid settings toml");
        settings.normalize();
        settings
    }

    pub fn save(&self) {
        if let Err(error) = self.try_save() {
            crate::log_msg(&format!("[settings] save failed: {error}"));
        }
    }

    pub fn try_save(&self) -> io::Result<()> {
        self.try_save_if_current(None)
    }

    pub(crate) fn try_save_if_current(
        &self,
        generation: Option<(&AtomicU32, u32)>,
    ) -> io::Result<()> {
        self.try_save_to(&Self::config_path(), generation)
    }

    fn try_save_to(&self, path: &Path, generation: Option<(&AtomicU32, u32)>) -> io::Result<()> {
        static SAVE_LOCK: Mutex<()> = Mutex::new(());
        let _guard = SAVE_LOCK
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let obsolete = || {
            generation
                .is_some_and(|(current, expected)| current.load(Ordering::Relaxed) != expected)
        };
        if obsolete() {
            return Ok(());
        }
        if self.load_error.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "settings were not loaded; repair the file and restart",
            ));
        }
        let baseline = self
            .save_baseline
            .0
            .as_deref()
            .map(Mutex::lock)
            .transpose()
            .map_err(|error| io::Error::other(error.to_string()))?;
        // 即使启动时读取成功，保存前仍须检查文件，避免覆盖后来损坏的配置。
        let document = Self::read_config::<SettingsDocument>(path)?;
        let (original, content) = match document {
            Some((raw, mut disk)) => {
                let content = if let Some(previous) = baseline.as_deref() {
                    if !self.merge_changes(previous, &mut disk.settings) {
                        return Ok(());
                    }
                    disk.extra.remove("auto_cleanup_interval_minutes");
                    toml::to_string_pretty(&disk)
                } else {
                    toml::to_string_pretty(self)
                };
                (Some(raw), content)
            }
            None => {
                std::fs::create_dir_all(path.parent().unwrap())?;
                (None, toml::to_string_pretty(self))
            }
        };
        let content = content.map_err(io::Error::other)?;
        let tmp_path = path.with_extension("toml.tmp");
        let commit = || {
            std::fs::write(&tmp_path, content)?;
            // 写临时文件期间发生手改或排入了更新的快照时，不再替换目标文件。
            if Self::read_text(path)? != original {
                return Err(io::Error::other("settings changed while saving"));
            }
            if obsolete() {
                return Ok(false);
            }
            Self::replace_config_file(&tmp_path, path)?;
            Ok(true)
        };
        let result = commit();
        if !matches!(result, Ok(true)) {
            let _ = std::fs::remove_file(&tmp_path);
        }
        if result? && let Some(mut previous) = baseline {
            *previous = Self {
                save_baseline: SaveBaseline::default(),
                ..self.clone()
            };
        }
        Ok(())
    }

    fn merge_changes(&self, previous: &Self, disk: &mut Self) -> bool {
        let mut changed = false;
        macro_rules! apply {
            ($($field:ident),+ $(,)?) => {
                $(if self.$field != previous.$field {
                    disk.$field.clone_from(&self.$field);
                    changed = true;
                })+
            };
        }
        apply!(
            always_on_top,
            run_at_startup,
            close_to_notification_area,
            show_optimization_notifications,
            language,
            debug_logging,
            cleanup_hotkey_enabled,
            cleanup_hotkey,
            auto_cleanup_enabled,
            auto_cleanup_threshold,
        );

        // 界面只操作已知位；两个待机选项表示同一项选择，必须一起提交。
        let mut mask = (previous.memory_areas ^ self.memory_areas) & MemoryAreas::all().bits();
        if mask != 0 {
            let standby =
                (MemoryAreas::STANDBY_LIST | MemoryAreas::STANDBY_LIST_LOW_PRIORITY).bits();
            if mask & standby != 0 {
                mask |= standby;
            }
            disk.memory_areas = (disk.memory_areas & !mask) | (self.memory_areas & mask);
            disk.normalize_memory_areas();
            changed = true;
        }

        if self.excluded_processes != previous.excluded_processes {
            disk.normalize_excluded_processes();
            let before = &previous.excluded_processes;
            let after = &self.excluded_processes;
            disk.excluded_processes
                .retain(|name| !before.contains(name) || after.contains(name));
            disk.excluded_processes
                .extend(after.iter().filter(|name| !before.contains(name)).cloned());
            disk.excluded_processes.sort();
            disk.excluded_processes.dedup();
            changed = true;
        }

        if self.cleanup_history != previous.cleanup_history {
            // 历史满时新增条目会挤掉最早记录，只将新增的尾段追加到磁盘历史。
            let before = &previous.cleanup_history;
            let after = &self.cleanup_history;
            let retained = (0..=before.len().min(after.len()))
                .rev()
                .find(|&n| before.ends_with(&after[..n]))
                .unwrap_or(0);
            if retained == before.len() || after.len() == MAX_CLEANUP_HISTORY_ENTRIES {
                disk.cleanup_history.extend_from_slice(&after[retained..]);
                disk.normalize_cleanup_history();
            } else {
                disk.cleanup_history.clone_from(after);
            }
            changed = true;
        }
        changed
    }

    pub fn memory_areas(&self) -> MemoryAreas {
        let mut areas = MemoryAreas::from_bits_truncate(self.memory_areas);
        if areas.contains(MemoryAreas::STANDBY_LIST)
            && areas.contains(MemoryAreas::STANDBY_LIST_LOW_PRIORITY)
        {
            areas.remove(MemoryAreas::STANDBY_LIST_LOW_PRIORITY);
        }
        areas
    }

    pub fn record_cleanup(&mut self, entry: CleanupHistoryEntry) {
        self.cleanup_history.push(entry);
        self.normalize_cleanup_history();
    }

    /// 返回供 `rust_i18n::set_locale` 使用的有效语言字符串。
    pub fn effective_locale(&self) -> &'static str {
        match self.language.as_str() {
            "zh-CN" => "zh-CN",
            "zh-TW" => "zh-TW",
            "en" => "en",
            _ => crate::win32::os::system_ui_locale(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::optimize::MemoryAreas;

    #[test]
    fn queued_saves_share_the_close_baseline_and_skip_obsolete_generations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let mut live = Settings::load_from(&path);
        live.language = "zh-TW".into();
        let queued = live.clone();
        let generation = AtomicU32::new(1);
        std::fs::write(&path, "language = [").unwrap();
        assert!(queued.try_save_to(&path, Some((&generation, 1))).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "language = [");

        std::fs::write(&path, "debug_logging = true").unwrap();
        queued.try_save_to(&path, Some((&generation, 1))).unwrap();
        let saved = Settings::load_from(&path);
        assert_eq!(saved.language, "zh-TW");
        assert!(saved.debug_logging);

        generation.store(2, Ordering::Relaxed);
        live.language = "auto".into();
        live.try_save_to(&path, None).unwrap();
        queued.try_save_to(&path, Some((&generation, 1))).unwrap();
        let closed = Settings::load_from(&path);
        assert_eq!(closed.language, "auto");
        assert!(closed.debug_logging);
    }

    #[test]
    fn legacy_history_loads_without_new_fields() {
        let settings = Settings::from_toml(
            r#"
[[cleanup_history]]
completed_at_unix_secs = 1
source = "manual"
selected_areas = 43
completed_count = 4
failed_count = 0
duration_millis = 1
memory_load_before = 50
memory_load_after = 49
available_before = 1
available_after = 2
"#,
        );
        assert!(settings.cleanup_history[0].failure_details.is_empty());
        assert!(settings.cleanup_history[0].memory_sample_available);
    }

    #[test]
    fn history_preserves_failure_details_and_missing_samples() {
        let mut entry =
            CleanupHistoryEntry::new(CleanupHistorySource::Manual, 64, 0, 1, 1, 0, 0, 0, 0);
        entry
            .failure_details
            .push("Volume{x}: access denied".into());
        entry.memory_sample_available = false;
        let restored: CleanupHistoryEntry =
            toml::from_str(&toml::to_string(&entry).unwrap()).unwrap();
        assert_eq!(entry, restored);
    }

    #[test]
    fn default_settings_match_documented_values() {
        let settings = Settings::default();
        assert!(settings.close_to_notification_area);
        assert!(!settings.run_at_startup);
        assert!(settings.show_optimization_notifications);
        assert_eq!(settings.memory_areas, MemoryAreas::DEFAULT.bits());
        assert_eq!(settings.memory_areas, 43);
        assert_eq!(settings.language, "auto");
        assert!(settings.cleanup_hotkey_enabled);
        assert_eq!(
            settings.cleanup_hotkey,
            crate::win32::hotkey::HotkeyBinding::DEFAULT_CLEANUP
        );
        assert!(!settings.auto_cleanup_enabled);
        assert_eq!(settings.auto_cleanup_threshold, 0);
    }

    #[test]
    fn toml_roundtrip_preserves_fields() {
        let original = Settings {
            always_on_top: true,
            debug_logging: true,
            language: "en".into(),
            memory_areas: MemoryAreas::WORKING_SET.bits(),
            auto_cleanup_enabled: true,
            ..Default::default()
        };
        let restored: Settings = toml::from_str(&toml::to_string(&original).unwrap()).unwrap();
        assert!(restored.always_on_top);
        assert!(restored.debug_logging);
        assert_eq!(restored.language, "en");
        assert_eq!(restored.memory_areas, MemoryAreas::WORKING_SET.bits());
        assert!(restored.auto_cleanup_enabled);
    }

    #[test]
    fn legacy_scheduled_cleanup_field_is_ignored() {
        let settings = Settings::from_toml(
            "auto_cleanup_enabled = true\nauto_cleanup_threshold = 90\nauto_cleanup_interval_minutes = 30",
        );
        assert!(settings.auto_cleanup_enabled);
        assert_eq!(settings.auto_cleanup_threshold, 90);
        assert!(
            !toml::to_string(&settings)
                .expect("settings serialize")
                .contains("auto_cleanup_interval_minutes")
        );
    }

    #[test]
    fn auto_cleanup_threshold_is_clamped_to_100() {
        let settings = Settings::from_toml("auto_cleanup_threshold = 150");
        assert_eq!(settings.auto_cleanup_threshold, 100);
    }

    #[test]
    fn cleanup_history_retains_the_newest_entries() {
        let mut settings = Settings::default();
        for timestamp in 0..=MAX_CLEANUP_HISTORY_ENTRIES as u64 {
            settings.record_cleanup(CleanupHistoryEntry {
                completed_at_unix_secs: timestamp,
                source: CleanupHistorySource::Manual,
                selected_areas: MemoryAreas::WORKING_SET.bits(),
                completed_count: 1,
                failed_count: 0,
                duration_millis: 1,
                memory_load_before: 50,
                memory_load_after: 49,
                available_before: 1,
                available_after: 2,
                failure_details: Vec::new(),
                memory_sample_available: true,
            });
        }

        assert_eq!(settings.cleanup_history.len(), MAX_CLEANUP_HISTORY_ENTRIES);
        assert_eq!(settings.cleanup_history[0].completed_at_unix_secs, 1);
    }

    #[test]
    fn effective_locale_resolves_explicit_values() {
        let settings = Settings {
            language: "en".into(),
            ..Default::default()
        };
        assert_eq!(settings.effective_locale(), "en");
        let settings = Settings {
            language: "zh-CN".into(),
            ..Default::default()
        };
        assert_eq!(settings.effective_locale(), "zh-CN");
    }

    #[test]
    fn effective_locale_auto_returns_supported_locale() {
        let settings = Settings::default();
        assert!(matches!(
            settings.effective_locale(),
            "zh-CN" | "zh-TW" | "en"
        ));
    }

    #[test]
    fn traditional_chinese_survives_normalization() {
        let settings = Settings::from_toml(r#"language = "zh-TW""#);
        assert_eq!(settings.language, "zh-TW");
        assert_eq!(settings.effective_locale(), "zh-TW");
    }

    #[test]
    fn normalize_language_resets_unknown_values() {
        let settings = Settings::from_toml("language = \"fr\"");
        assert_eq!(settings.language, "auto");
    }

    #[test]
    fn standby_areas_are_mutually_exclusive_after_normalize() {
        let both = MemoryAreas::STANDBY_LIST.bits() | MemoryAreas::STANDBY_LIST_LOW_PRIORITY.bits();
        let settings = Settings::from_toml(&format!("memory_areas = {both}"));
        let areas = settings.memory_areas();
        assert!(areas.contains(MemoryAreas::STANDBY_LIST));
        assert!(!areas.contains(MemoryAreas::STANDBY_LIST_LOW_PRIORITY));
    }

    #[test]
    fn removed_memory_area_bits_are_discarded() {
        let removed_registry_cache = 1u32 << 7;
        let stored = MemoryAreas::WORKING_SET.bits() | removed_registry_cache;
        let settings = Settings::from_toml(&format!("memory_areas = {stored}"));
        assert_eq!(settings.memory_areas, MemoryAreas::WORKING_SET.bits());
    }

    #[test]
    fn unknown_memory_area_bits_are_preserved() {
        let future_area = 1u32 << 31;
        let stored = MemoryAreas::WORKING_SET.bits() | future_area;
        let settings = Settings::from_toml(&format!("memory_areas = {stored}"));
        assert_eq!(settings.memory_areas, stored);
        assert_eq!(settings.memory_areas(), MemoryAreas::WORKING_SET);
    }

    #[test]
    fn normalize_excluded_processes_dedupes_and_strips_exe() {
        let settings =
            Settings::from_toml(r#"excluded_processes = ["Chrome.exe", "chrome", "  Firefox  "]"#);
        assert_eq!(
            settings.excluded_processes,
            vec!["chrome".to_string(), "firefox".to_string()]
        );
    }
}
