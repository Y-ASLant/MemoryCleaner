use memory_cleaner::optimize::MemoryAreas;
use memory_cleaner::settings::{
    CleanupHistoryEntry, CleanupHistorySource, MAX_CLEANUP_HISTORY_ENTRIES, Settings,
};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static APPDATA_TEST_LOCK: Mutex<()> = Mutex::new(());

fn with_temp_appdata<F>(run: F)
where
    F: FnOnce(&std::path::Path),
{
    let _guard = APPDATA_TEST_LOCK.lock().expect("app_data test lock");
    let temp = tempfile::tempdir().expect("tempdir");
    let previous = std::env::var_os("APPDATA");
    // SAFETY: 测试默认串行，返回前恢复 APPDATA。
    unsafe {
        std::env::set_var("APPDATA", temp.path());
    }

    run(temp.path());

    if let Some(path) = previous {
        unsafe {
            std::env::set_var("APPDATA", path);
        }
    } else {
        unsafe {
            std::env::remove_var("APPDATA");
        }
    }
}

#[test]
fn settings_save_and_load_roundtrip_in_temp_config_dir() {
    with_temp_appdata(|app_data| {
        fs::create_dir_all(app_data.join("MemoryCleaner")).expect("create config dir");

        let settings = Settings {
            always_on_top: true,
            close_to_notification_area: false,
            memory_areas: MemoryAreas::WORKING_SET.bits(),
            language: "zh-CN".into(),
            debug_logging: true,
            excluded_processes: vec!["chrome".into()],
            auto_cleanup_enabled: true,
            ..Settings::default()
        };
        settings.save();

        let loaded = Settings::load();
        assert!(loaded.always_on_top);
        assert!(!loaded.close_to_notification_area);
        assert_eq!(loaded.memory_areas, MemoryAreas::WORKING_SET.bits());
        assert_eq!(loaded.language, "zh-CN");
        assert!(loaded.debug_logging);
        assert_eq!(loaded.excluded_processes, vec!["chrome".to_string()]);
        assert!(loaded.auto_cleanup_enabled);
    });
}

#[test]
fn settings_save_uses_atomic_replace() {
    with_temp_appdata(|app_data| {
        Settings::default().save();

        let final_path: PathBuf = app_data.join("MemoryCleaner").join("settings.toml");
        let tmp_path = final_path.with_extension("toml.tmp");

        assert!(final_path.is_file());
        assert!(!tmp_path.exists());
    });
}

#[test]
fn settings_save_reports_directory_errors() {
    with_temp_appdata(|app_data| {
        fs::write(app_data.join("MemoryCleaner"), "blocks config directory").unwrap();
        assert!(Settings::default().try_save().is_err());
    });
}

#[test]
fn settings_save_replaces_existing_file() {
    with_temp_appdata(|_| {
        Settings::default().save();
        let updated = Settings {
            always_on_top: true,
            ..Settings::default()
        };
        updated.save();
        assert!(Settings::load().always_on_top);
    });
}

#[test]
fn traditional_chinese_persists_across_restarts() {
    with_temp_appdata(|_| {
        let settings = Settings {
            language: "zh-TW".into(),
            cleanup_hotkey_enabled: false,
            ..Settings::default()
        };
        settings.save();
        let restored = Settings::load();
        assert_eq!(restored.language, "zh-TW");
        assert_eq!(restored.effective_locale(), "zh-TW");
        assert!(!restored.cleanup_hotkey_enabled);
    });
}

#[test]
fn damaged_file_survives_close_until_a_successful_reload() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let broken = "run_at_startup = true\nlanguage = 'zh-TW'\nexcluded_processes = [";
        fs::write(&path, broken).unwrap();
        let fallback = Settings::load();
        let diagnostic = fallback.load_error.as_deref().unwrap();
        assert!(diagnostic.contains("settings.toml:3:"));
        assert!(!diagnostic.contains("excluded_processes = ["));
        assert!(fallback.load_error.is_some());
        assert!(fallback.try_save().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        let valid = "run_at_startup = true\nlanguage = 'zh-TW'\n";
        fs::write(&path, valid).unwrap();
        assert!(fallback.try_save().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), valid);
        let restored = Settings::load();
        assert!(restored.run_at_startup);
        restored.try_save().unwrap();
    });
}

#[test]
fn read_failure_cannot_become_a_first_run_when_the_path_recovers() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        fs::create_dir_all(&path).unwrap();
        let fallback = Settings::load();
        assert!(fallback.load_error.is_some());
        fs::remove_dir(&path).unwrap();
        assert!(fallback.try_save().is_err());
        assert!(!path.exists());
        let first_run = Settings::load();
        assert!(first_run.load_error.is_none());
        first_run.try_save().unwrap();
        assert!(!fs::read_to_string(path).unwrap().contains("load_error"));
    });
}

#[test]
fn empty_existing_configuration_is_not_a_fresh_install() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for empty in [
            "",
            " \n",
            "# comment\r\n # another",
            "\u{feff}",
            "\u{feff} \t\r\n",
            "\u{feff}# comment\r\n\t# another\r\n",
        ] {
            fs::write(&path, empty).unwrap();
            let fallback = Settings::load();
            assert!(fallback.load_error.is_some());
            assert!(fallback.try_save().is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), empty);
        }
    });
}

#[test]
fn valid_bom_document_survives_an_unchanged_close_and_accepts_edits() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "\u{feff}# language\r\nlanguage = 'zh-TW'\r\n";
        fs::write(&path, text).unwrap();
        let mut settings = Settings::load();
        assert!(settings.load_error.is_none());
        assert_eq!(settings.language, "zh-TW");
        settings.save();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        settings.always_on_top = true;
        settings.try_save().unwrap();
        let saved = Settings::load();
        assert!(saved.always_on_top);
        assert_eq!(saved.language, "zh-TW");
    });
}

#[test]
fn damaged_after_load_blocks_edits_and_close_without_losing_pending_changes() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        Settings::default().try_save().unwrap();
        let mut settings = Settings::load();
        settings.auto_cleanup_threshold = 87;
        for damaged in [
            b"".as_slice(),
            b"\xef\xbb\xbf # comment\r\n",
            b"language = 'private",
            b"auto_cleanup_threshold = '90'",
            b"\xff\xfe",
        ] {
            fs::write(&path, damaged).unwrap();
            let error = settings.try_save().unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(!error.to_string().contains("private"));
            settings.save();
            assert!(Settings::default().try_save().is_err());
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(settings.try_save().is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        fs::write(&path, "language = 'en'").unwrap();
        settings.try_save().unwrap();
        let saved = Settings::load();
        assert_eq!(saved.language, "en");
        assert_eq!(saved.auto_cleanup_threshold, 87);
    });
}

#[test]
fn successive_snapshots_commit_only_local_changes_even_when_reverted() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        let mut live = Settings::load();
        live.auto_cleanup_threshold = 85;
        live.clone().try_save().unwrap();
        fs::write(
            &path,
            "language = 'zh-CN'\nrun_at_startup = true\nfuture_option = 42\n",
        )
        .unwrap();
        live.auto_cleanup_threshold = 90;
        live.clone().try_save().unwrap();
        let saved = Settings::load();
        assert_eq!(saved.auto_cleanup_threshold, 90);
        assert!(saved.run_at_startup);
        assert_eq!(saved.language, "zh-CN");
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("future_option = 42")
        );

        live.auto_cleanup_threshold = 0;
        live.try_save().unwrap();
        assert_eq!(Settings::load().auto_cleanup_threshold, 0);
        fs::write(&path, "language = 'en'\nauto_cleanup_threshold = 94").unwrap();
        live.debug_logging = true;
        live.clone().try_save().unwrap();
        live.save();
        let closed = Settings::load();
        assert_eq!(closed.language, "en");
        assert_eq!(closed.auto_cleanup_threshold, 94);
        assert!(closed.debug_logging);
    });
}

#[test]
fn merge_memory_areas_by_bit_but_commit_standby_as_one_choice() {
    with_temp_appdata(|dir| {
        let path = dir.join("MemoryCleaner/settings.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let future = 1u32 << 31;
        let full = MemoryAreas::STANDBY_LIST.bits();
        let low = MemoryAreas::STANDBY_LIST_LOW_PRIORITY.bits();
        let work = MemoryAreas::WORKING_SET.bits();
        let cache = MemoryAreas::SYSTEM_FILE_CACHE.bits();
        fs::write(&path, format!("memory_areas = {future}")).unwrap();
        let mut live = Settings::load();
        fs::write(&path, format!("memory_areas = {}", future | cache | full)).unwrap();
        live.memory_areas = work;
        live.try_save().unwrap();
        assert_eq!(Settings::load().memory_areas, future | cache | full | work);
        live.memory_areas |= low;
        live.try_save().unwrap();
        assert_eq!(Settings::load().memory_areas, future | cache | low | work);
    });
}

fn history_entry(timestamp: u64) -> CleanupHistoryEntry {
    let mut entry =
        CleanupHistoryEntry::new(CleanupHistorySource::Manual, 1, 1, 0, 1, 50, 49, 1, 2);
    entry.completed_at_unix_secs = timestamp;
    entry
}

#[test]
fn concurrent_history_and_exclusion_changes_survive_rollover_and_close() {
    with_temp_appdata(|_| {
        let mut initial = Settings {
            excluded_processes: vec!["old".into(), "removed".into()],
            ..Settings::default()
        };
        for timestamp in 1..=MAX_CLEANUP_HISTORY_ENTRIES as u64 {
            initial.record_cleanup(history_entry(timestamp));
        }
        initial.try_save().unwrap();
        let mut live = Settings::load();
        let mut external = Settings::load();
        external.excluded_processes = vec!["external".into(), "removed".into()];
        external.record_cleanup(history_entry(101));
        external.try_save().unwrap();
        live.excluded_processes = vec!["local".into(), "old".into()];
        live.record_cleanup(history_entry(102));
        live.clone().try_save().unwrap();
        live.save();
        let saved = Settings::load();
        assert_eq!(saved.excluded_processes, ["external", "local"]);
        assert_eq!(saved.cleanup_history.len(), MAX_CLEANUP_HISTORY_ENTRIES);
        assert_eq!(saved.cleanup_history[0].completed_at_unix_secs, 3);
        assert!(
            saved
                .cleanup_history
                .ends_with(&[history_entry(101), history_entry(102)])
        );
    });
}
