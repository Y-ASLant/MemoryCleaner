use crate::optimize::MemoryAreas;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Runtime only. A fallback snapshot must not replace a recoverable file or change logon tasks.
    #[serde(skip)]
    pub load_error: Option<String>,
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

impl Default for Settings {
    fn default() -> Self {
        Self {
            load_error: None,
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
        let path = Self::config_path();
        let fallback = |detail: String| {
            crate::log_msg(&format!("[settings] cannot load {detail}"));
            Self {
                load_error: Some(detail),
                ..Self::default()
            }
        };
        let mut settings = match std::fs::read_to_string(&path) {
            Ok(content)
                if content.lines().all(|line| {
                    let line = line.trim();
                    line.is_empty() || line.starts_with('#')
                }) =>
            {
                fallback(format!("{}:1:1", path.display()))
            }
            Ok(content) => match toml::from_str(&content) {
                Ok(settings) => settings,
                Err(e) => {
                    // Show the location without copying any settings values into logs or UI.
                    let mut detail = path.display().to_string();
                    if let Some(prefix) = e.span().and_then(|span| content.get(..span.start)) {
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
                    fallback(detail)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => fallback(format!("{} ({e})", path.display())),
        };
        settings.normalize();
        settings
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

    pub fn try_save(&self) -> std::io::Result<()> {
        self.try_save_if_current(None)
    }

    pub(crate) fn try_save_if_current(
        &self,
        generation: Option<(&std::sync::atomic::AtomicU32, u32)>,
    ) -> std::io::Result<()> {
        static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = SAVE_LOCK
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        if generation.is_some_and(|(current, expected)| {
            current.load(std::sync::atomic::Ordering::Relaxed) != expected
        }) {
            return Ok(());
        }
        if self.load_error.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "settings were not loaded; repair the file and restart",
            ));
        }
        std::fs::create_dir_all(Self::config_dir())?;
        let content = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let final_path = Self::config_path();
        let tmp_path = final_path.with_extension("toml.tmp");
        std::fs::write(&tmp_path, content)?;
        if let Err(error) = Self::replace_config_file(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error);
        }
        Ok(())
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
    fn obsolete_save_is_skipped_before_touching_disk() {
        let current = std::sync::atomic::AtomicU32::new(2);
        Settings::default()
            .try_save_if_current(Some((&current, 1)))
            .expect("skip obsolete save");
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
