use crate::settings::Settings;

/// 将 Windows UI 语言 ID 映射为受支持的应用语言。
pub fn locale_from_lang_id(lang_id: u16) -> &'static str {
    match lang_id {
        // Taiwan, Hong Kong, Macao and the neutral Traditional Chinese locale.
        0x0404 | 0x0c04 | 0x1404 | 0x7c04 => "zh-TW",
        id if id & 0x03ff == 0x04 => "zh-CN",
        _ => "en",
    }
}

/// 返回当前语言环境下的列表分隔符。
pub fn list_separator() -> &'static str {
    match rust_i18n::locale().as_ref() {
        "en" => ", ",
        _ => "、",
    }
}

/// 按设置中的有效语言写入全局 i18n 状态。
pub fn apply(settings: &Settings) {
    rust_i18n::set_locale(settings.effective_locale());
}

#[cfg(test)]
pub fn with_locale<F: FnOnce()>(locale: &str, run: F) {
    use std::sync::Mutex;

    static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCALE_TEST_LOCK.lock().expect("locale test lock");
    rust_i18n::set_locale(locale);
    run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_from_lang_id_maps_chinese_and_english() {
        assert_eq!(locale_from_lang_id(0x0804), "zh-CN");
        assert_eq!(locale_from_lang_id(0x0409), "en");
        assert_eq!(locale_from_lang_id(0x040c), "en");
    }

    #[test]
    fn chinese_regions_use_their_own_script() {
        for id in [0x0404, 0x0c04, 0x1404, 0x7c04] {
            assert_eq!(locale_from_lang_id(id), "zh-TW", "lang id {id:04x}");
        }
        for id in [0x0804, 0x1004, 0x0004] {
            assert_eq!(locale_from_lang_id(id), "zh-CN");
        }
    }

    #[test]
    fn traditional_chinese_switches_without_restarting() {
        with_locale("zh-TW", || {
            assert_eq!(rust_i18n::t!("memory.physical"), "實體記憶體");
            assert_eq!(rust_i18n::t!("settings.language_tw"), "繁體中文（台灣）");
            assert_eq!(list_separator(), "、");
            assert_eq!(
                crate::messages::build_cleanup_result_message(
                    0,
                    crate::optimize::MemoryAreas::WORKING_SET
                        | crate::optimize::MemoryAreas::STANDBY_LIST,
                    "",
                ),
                "清理失敗：工作集、待命清單"
            );
            rust_i18n::set_locale("en");
            assert_eq!(rust_i18n::t!("memory.physical"), "Physical Memory");
            rust_i18n::set_locale("zh-CN");
            assert_eq!(rust_i18n::t!("memory.physical"), "物理内存");
        });
    }

    #[test]
    fn disabled_cleanup_hint_fits_one_line() {
        with_locale("zh-TW", || {
            // The 520 px window has room for 30 CJK glyphs beside the switch.
            assert!(
                rust_i18n::t!("settings.auto_cleanup_status_disabled")
                    .chars()
                    .count()
                    <= 30
            );
        });
    }

    #[test]
    fn list_separator_follows_active_locale() {
        with_locale("zh-CN", || assert_eq!(list_separator(), "、"));
        with_locale("en", || assert_eq!(list_separator(), ", "));
    }
}
