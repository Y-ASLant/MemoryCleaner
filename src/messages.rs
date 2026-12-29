use std::borrow::Cow;

use rust_i18n::t;

use crate::locale::list_separator;
use crate::memory::MemoryStatus;
use crate::optimize::MemoryAreas;

pub fn format_freed_message(avail_before: u64, avail_after: u64) -> String {
    if avail_after > avail_before {
        format!(
            "+{}",
            MemoryStatus::format_bytes(avail_after - avail_before)
        )
    } else {
        String::new()
    }
}

pub fn format_cleanup_effect(
    avail_before: u64,
    avail_after: u64,
    memory_load_before: u32,
    memory_load_after: u32,
) -> String {
    let freed = format_freed_message(avail_before, avail_after);
    let pressure = t!(
        "cleanup.pressure_change",
        before = memory_load_before,
        after = memory_load_after
    )
    .into_owned();

    if freed.is_empty() {
        pressure
    } else {
        format!("{freed} · {pressure}")
    }
}

pub fn build_cleanup_result_message(
    completed: usize,
    failed: MemoryAreas,
    freed_detail: &str,
) -> String {
    if failed.is_empty() {
        return if completed == 0 {
            t!("cleanup.none").into_owned()
        } else if freed_detail.is_empty() {
            t!("cleanup.completed", count = completed).into_owned()
        } else {
            t!("cleanup.completed_detail", detail = freed_detail).into_owned()
        };
    }

    let separator = list_separator();
    let mut errors = String::new();
    for area in failed.iter() {
        if !errors.is_empty() {
            errors.push_str(separator);
        }
        errors.push_str(&area.label());
    }
    if completed == 0 {
        t!("cleanup.failed", errors = errors).into_owned()
    } else if freed_detail.is_empty() {
        t!("cleanup.partial", count = completed, errors = errors).into_owned()
    } else {
        t!(
            "cleanup.partial_detail",
            count = completed,
            errors = errors,
            detail = freed_detail
        )
        .into_owned()
    }
}

pub(crate) struct CleanupMessages {
    pub log_line: Option<String>,
    pub toast: Option<(Cow<'static, str>, String)>,
}

pub(crate) fn cleanup_messages(
    completed: usize,
    failed: MemoryAreas,
    effect: &str,
    notify: bool,
    debug: bool,
) -> CleanupMessages {
    // Only a successful toast has a shorter body than the log entry.
    let compact = notify && completed > 0 && failed.is_empty() && !effect.is_empty();
    let status = if debug || (notify && !compact) {
        build_cleanup_result_message(completed, failed, effect)
    } else {
        String::new()
    };
    let log_line = debug.then(|| format!("[optimize] result: {status}"));
    let toast = notify.then(|| {
        if compact {
            (
                t!("notification.optimize_title"),
                effect.replace(" · ", " ").replace(" → ", "→"),
            )
        } else {
            (t!("notification.result_title"), status)
        }
    });
    CleanupMessages { log_line, toast }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::with_locale;

    #[test]
    fn toast_shows_effect_first_and_never_hides_errors() {
        with_locale("zh-TW", || {
            let effect = "+1.42 GB · 39% → 30%";
            let toast = |completed, failed, detail: &str| {
                cleanup_messages(completed, failed, detail, true, false)
                    .toast
                    .unwrap()
            };
            let (title, body) = toast(1, MemoryAreas::empty(), effect);
            assert_eq!(title, "清理完成");
            assert_eq!(body, "+1.42 GB 39%→30%");
            for completed in [0, 1] {
                let (title, body) = toast(completed, MemoryAreas::WORKING_SET, effect);
                assert!(!title.contains("完成"));
                assert!(body.contains("工作集") && body.contains("失敗"));
            }
            assert_eq!(toast(0, MemoryAreas::empty(), "").1, "未執行清理");
            assert_eq!(toast(1, MemoryAreas::empty(), "45% → 46%").1, "45%→46%");
        });
    }

    #[test]
    fn compact_toast_does_not_shorten_the_log() {
        with_locale("en", || {
            for notify in [false, true] {
                let messages = cleanup_messages(2, MemoryAreas::empty(), "80% → 75%", notify, true);
                assert!(messages.log_line.unwrap().contains("Completed · 80% → 75%"));
                assert_eq!(
                    messages.toast.map(|(_, body)| body),
                    notify.then(|| "80%→75%".to_string())
                );
            }
        });
    }

    #[test]
    fn format_freed_message_only_when_memory_increased() {
        assert_eq!(format_freed_message(1_000, 2_000_000_000), "+1.86 GB");
        assert_eq!(format_freed_message(2_000, 1_000), "");
    }

    #[test]
    fn cleanup_effect_reports_pressure_even_without_more_available_memory() {
        with_locale("en", || {
            assert_eq!(format_cleanup_effect(2_000, 1_000, 80, 81), "80% → 81%");
            assert_eq!(
                format_cleanup_effect(1_000, 2_000_000_000, 80, 75),
                "+1.86 GB · 80% → 75%"
            );
        });
    }

    #[test]
    fn build_cleanup_result_message_variants_zh() {
        with_locale("zh-CN", || {
            let none = MemoryAreas::empty();
            assert_eq!(build_cleanup_result_message(0, none, ""), "未执行清理");
            assert_eq!(
                build_cleanup_result_message(0, MemoryAreas::WORKING_SET, ""),
                "清理失败：工作集"
            );
            assert_eq!(
                build_cleanup_result_message(1, none, ""),
                "清理完成（1 项）"
            );
            assert_eq!(
                build_cleanup_result_message(1, none, "+512.00 MB"),
                "清理完成 · +512.00 MB"
            );
            assert_eq!(
                build_cleanup_result_message(2, MemoryAreas::MODIFIED_PAGE_LIST, ""),
                "完成 2 项，失败：已修改页面"
            );
        });
    }

    #[test]
    fn build_cleanup_result_message_variants_en() {
        with_locale("en", || {
            assert_eq!(
                build_cleanup_result_message(0, MemoryAreas::empty(), ""),
                "No cleanup performed"
            );
            let failed = MemoryAreas::WORKING_SET | MemoryAreas::MODIFIED_PAGE_LIST;
            assert_eq!(
                build_cleanup_result_message(0, failed, ""),
                "Cleanup failed: Working Set, Modified Page List"
            );
            assert_eq!(
                build_cleanup_result_message(1, MemoryAreas::empty(), ""),
                "Completed (1 items)"
            );
            assert_eq!(
                build_cleanup_result_message(2, MemoryAreas::MODIFIED_PAGE_LIST, ""),
                "2 done, failed: Modified Page List"
            );
        });
    }
}
