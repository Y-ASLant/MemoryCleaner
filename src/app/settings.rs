use super::*;

/// 保留未知区域位，只用当前版本支持的区域判断是否需要重新同步监视器。
fn update_memory_area(settings: &mut Settings, area: MemoryAreas, enabled: bool) -> bool {
    let mut areas = settings.memory_areas();
    let was_empty = areas.is_empty();
    if enabled {
        // 待机列表变体互斥。
        match area {
            MemoryAreas::STANDBY_LIST => areas.remove(MemoryAreas::STANDBY_LIST_LOW_PRIORITY),
            MemoryAreas::STANDBY_LIST_LOW_PRIORITY => areas.remove(MemoryAreas::STANDBY_LIST),
            _ => {}
        }
    }
    areas.set(area, enabled);
    settings.memory_areas = (settings.memory_areas & !MemoryAreas::all().bits()) | areas.bits();
    was_empty != areas.is_empty()
}

impl MemoryCleanerApp {
    pub fn apply_locale(&mut self, cx: &mut Context<Self>) {
        locale::apply(&self.settings);
        self.refresh_memory();
        if !self.is_optimizing {
            self.optimize_result_timer.take();
            self.optimize_status.clear();
            self.optimize_has_errors = false;
            self.optimize_step.clear();
        }
        if !self.is_refreshing_icon_cache {
            self.icon_cache_result_timer.take();
            self.icon_cache_status.clear();
        }
        self.sync_tray();
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn set_memory_area(&mut self, area: MemoryAreas, enabled: bool, cx: &mut Context<Self>) {
        if self.is_optimizing {
            return;
        }

        if update_memory_area(&mut self.settings, area, enabled) {
            self.sync_auto_cleanup_monitors(cx);
        }
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn add_excluded_process_by_name(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.is_optimizing {
            return;
        }
        let normalized = win32::process::normalize_process_name(name);
        if normalized.is_empty() {
            return;
        }
        if self
            .settings
            .excluded_processes
            .iter()
            .any(|existing| existing == &normalized)
        {
            return;
        }
        self.settings.excluded_processes.push(normalized);
        self.settings.excluded_processes.sort();
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn remove_excluded_process(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.is_optimizing {
            return;
        }
        let normalized = win32::process::normalize_process_name(name);
        self.settings
            .excluded_processes
            .retain(|existing| existing != &normalized);
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn open_window_behavior_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::layout::{
            DIALOG_PADDING_HORIZONTAL, DIALOG_PADDING_TOP, WINDOW_BEHAVIOR_DIALOG_WIDTH,
        };
        use crate::ui::settings_page::render_window_behavior_dialog;

        let notifications_blocked = crate::win32::notification::blocked_by_windows();
        self.cancel_cleanup_hotkey_recording(cx);

        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let weak = weak.clone();
            dialog
                .title(t!("dialog.window_behavior"))
                .w(px(WINDOW_BEHAVIOR_DIALOG_WIDTH))
                .pt(px(DIALOG_PADDING_TOP))
                .pb(px(CONTENT_PADDING))
                .pl(px(DIALOG_PADDING_HORIZONTAL))
                .pr(px(DIALOG_PADDING_HORIZONTAL))
                .overlay_closable(false)
                .content({
                    let weak = weak.clone();
                    move |content, _window, cx| {
                        content.child(render_window_behavior_dialog(
                            weak.clone(),
                            notifications_blocked,
                            cx,
                        ))
                    }
                })
        });
    }

    pub fn open_cleanup_history_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::cleanup_history::render_cleanup_history_dialog;
        use crate::ui::layout::{
            DIALOG_PADDING_HORIZONTAL, DIALOG_PADDING_TOP, WINDOW_BEHAVIOR_DIALOG_WIDTH,
        };

        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let weak = weak.clone();
            dialog
                .title(t!("cleanup.history"))
                .w(px(WINDOW_BEHAVIOR_DIALOG_WIDTH))
                .pt(px(DIALOG_PADDING_TOP))
                .pb(px(DIALOG_PADDING_TOP))
                .pl(px(DIALOG_PADDING_HORIZONTAL))
                .pr(px(DIALOG_PADDING_HORIZONTAL))
                .overlay_closable(false)
                .content(move |content, _window, cx| {
                    content.child(render_cleanup_history_dialog(weak.clone(), cx))
                })
        });
    }

    pub fn set_always_on_top(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = win32::window::set_always_on_top(window, enabled) {
            crate::log_msg(&format!(
                "[window] set_always_on_top({enabled}) failed: {error:#}"
            ));
            cx.notify();
            return;
        }
        self.settings.always_on_top = enabled;
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn set_close_to_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.close_to_notification_area = enabled;
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub(super) fn sync_startup_on_launch(&mut self, cx: &mut Context<Self>) {
        self.update_startup(None, cx);
    }

    pub fn set_run_at_startup(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.update_startup(Some(enabled), cx);
    }

    fn update_startup(&mut self, requested: Option<bool>, cx: &mut Context<Self>) {
        if let Some(tray) = &self.tray {
            tray.set_startup_state(self.settings.run_at_startup, false);
        }
        if self.settings.load_error.is_some() || self.startup_setting_pending {
            return;
        }
        self.startup_setting_pending = true;
        self.startup_setting_failed = false;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = smol::unblock(move || match requested {
                Some(enabled) => win32::startup::set_enabled(enabled).map(|()| enabled),
                None => win32::startup::migrate_existing(),
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                app.startup_setting_pending = false;
                app.startup_setting_failed = result.is_err();
                match result {
                    Ok(enabled) => {
                        if app.settings.run_at_startup != enabled {
                            app.settings.run_at_startup = enabled;
                            if requested.is_some() {
                                app.queue_settings_save(cx);
                            }
                        }
                    }
                    Err(error) => crate::log_msg(&format!("[startup] sync failed: {error:#}")),
                }
                if let Some(tray) = &app.tray {
                    tray.set_startup_state(app.settings.run_at_startup, true);
                }
                app.sync_tray();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_show_optimization_notifications(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.show_optimization_notifications = enabled;
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn set_auto_cleanup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.settings.auto_cleanup_enabled == enabled {
            return;
        }
        self.settings.auto_cleanup_enabled = enabled;
        self.sync_auto_cleanup_monitors(cx);
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub fn set_auto_cleanup_threshold(&mut self, value: u32, cx: &mut Context<Self>) {
        let value = value.min(100);
        if self.settings.auto_cleanup_threshold == value {
            return;
        }
        self.settings.auto_cleanup_threshold = value;
        self.sync_threshold_cleanup_monitor(cx);
        self.sync_tray();
        self.queue_settings_save(cx);
        cx.notify();
    }

    pub(super) fn sync_cleanup_hotkey(&mut self) -> bool {
        self.cleanup_hotkey_failed = match win32::hotkey::sync(&self.settings) {
            Ok(()) => false,
            Err(error) => {
                crate::log_msg(&format!("[hotkey] sync failed: {error:#}"));
                true
            }
        };
        !self.cleanup_hotkey_failed
    }

    pub fn set_cleanup_hotkey_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let previous = self.settings.cleanup_hotkey_enabled;
        self.settings.cleanup_hotkey_enabled = enabled;
        if self.sync_cleanup_hotkey() {
            if !enabled {
                self.cleanup_hotkey_recording = false;
            }
            self.queue_settings_save(cx);
        } else {
            self.settings.cleanup_hotkey_enabled = previous;
        }
        cx.notify();
    }

    pub fn start_cleanup_hotkey_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.cleanup_hotkey_enabled {
            return;
        }
        self.cleanup_hotkey_recording = true;
        self.cleanup_hotkey_failed = false;
        window.focus(&self.hotkey_capture_focus, cx);
        cx.notify();
    }

    pub fn handle_cleanup_hotkey_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if !self.cleanup_hotkey_recording {
            return;
        }

        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            self.cleanup_hotkey_recording = false;
            cx.notify();
            return;
        }

        let keystroke = &event.keystroke;
        let Some(chord) = win32::hotkey::HotkeyBinding::format_chord(
            keystroke.modifiers.control,
            keystroke.modifiers.alt,
            keystroke.modifiers.shift,
            keystroke.modifiers.platform,
            &keystroke.key,
        ) else {
            return;
        };

        let previous = std::mem::replace(&mut self.settings.cleanup_hotkey, chord);
        self.cleanup_hotkey_recording = false;
        if self.sync_cleanup_hotkey() {
            self.queue_settings_save(cx);
        } else {
            self.settings.cleanup_hotkey = previous;
        }
        cx.notify();
    }

    pub fn cancel_cleanup_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        if self.cleanup_hotkey_recording {
            self.cleanup_hotkey_recording = false;
            cx.notify();
        }
    }

    pub fn set_debug_logging(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.debug_logging = enabled;
        crate::log::set_debug_enabled(enabled);
        if enabled {
            crate::log::write(&t!(
                "log.debug_enabled",
                path = crate::log::log_file_path().display().to_string()
            ));
        }
        self.queue_settings_save(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryAreas, Settings, update_memory_area};

    #[test]
    fn changing_areas_keeps_unknown_bits_out_of_monitor_decisions() {
        let unknown = 1 << 31;
        let mut settings = Settings {
            memory_areas: unknown | MemoryAreas::STANDBY_LIST.bits(),
            ..Settings::default()
        };
        let low = MemoryAreas::STANDBY_LIST_LOW_PRIORITY;
        assert!(!update_memory_area(&mut settings, low, true));
        assert_eq!(settings.memory_areas, unknown | low.bits());
        assert!(update_memory_area(&mut settings, low, false));
        assert_eq!(settings.memory_areas, unknown);
        let working_set = MemoryAreas::WORKING_SET;
        assert!(update_memory_area(&mut settings, working_set, true));
        assert_eq!(settings.memory_areas, unknown | working_set.bits());
    }
}
