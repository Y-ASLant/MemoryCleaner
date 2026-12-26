use memory_cleaner::optimize::MemoryAreas;
use memory_cleaner::settings::Settings;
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
        fs::write(&path, " \n").unwrap();
        let s = Settings::load();
        assert!(s.try_save().is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), " \n");
    });
}
