use std::time::Duration;

use rust_i18n::t;
use smol::Timer;
use smol::channel::Sender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::app::MemoryCleanerApp;
use crate::auto_cleanup::AutoCleanupStatus;
use crate::memory::{MemorySection, SystemWorkingSet};

/// 优化进行中每次旋转 90° 的间隔。
const SPIN_STEP_MS: u64 = 96;
/// 四张等大的正方形 RGBA 图，按顺时针方向排列。
const TRAY_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray.rgba"));
const FRAME_BYTES: usize = TRAY_RGBA.len() / 4;
const TRAY_ICON_SIZE: u32 = (FRAME_BYTES / 4).isqrt() as u32;

struct TrayMenuState {
    locale: String,
    window_visible: bool,
    run_at_startup: bool,
    auto_cleanup: AutoCleanupStatus,
}

impl TrayMenuState {
    fn new(
        locale: &str,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup: AutoCleanupStatus,
    ) -> Self {
        Self {
            locale: locale.to_string(),
            window_visible,
            run_at_startup,
            auto_cleanup,
        }
    }

    /// 记录目标状态，并报告原生菜单文案是否需要更新。
    fn changed(
        &mut self,
        locale: &str,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup: AutoCleanupStatus,
    ) -> bool {
        if self.locale == locale
            && self.window_visible == window_visible
            && self.run_at_startup == run_at_startup
            && self.auto_cleanup == auto_cleanup
        {
            return false;
        }
        self.locale.clear();
        self.locale.push_str(locale);
        self.window_visible = window_visible;
        self.run_at_startup = run_at_startup;
        self.auto_cleanup = auto_cleanup;
        true
    }
}

// Native check items toggle before dispatch, even if the logical value stays unchanged.
fn sync_startup_item(item: &CheckMenuItem, checked: bool, enabled: bool) {
    item.set_checked(checked);
    item.set_enabled(enabled);
}

pub struct Tray {
    icon: TrayIcon,
    icon_frames: [Icon; 4],
    optimize: MenuItem,
    run_at_startup: CheckMenuItem,
    auto_cleanup: CheckMenuItem,
    toggle_window: MenuItem,
    quit: MenuItem,
    menu_state: TrayMenuState,
    tooltip: Option<String>,
    spin: Option<gpui_kit::Task<()>>,
}

#[derive(Debug, Clone)]
pub enum TrayCommand {
    ActivateWindow,
    RefreshTooltip,
    /// 全局热键（`RegisterHotKey`）触发的内存清理。
    Optimize,
    /// Some 为进入低内存的时间；None 表示高内存通知已解除本轮压力。
    MemoryPressure(std::thread::ThreadId, Option<std::time::Instant>),
    MemoryMonitorFailed(std::thread::ThreadId),
    MenuAction(String),
}

impl Tray {
    pub fn install(
        tx: Sender<TrayCommand>,
        run_at_startup: bool,
        auto_cleanup_enabled: bool,
    ) -> anyhow::Result<Self> {
        install_event_handlers(tx);

        let optimize = MenuItem::with_id("optimize", t!("tray.optimize"), true, None);
        let run_at_startup_item = CheckMenuItem::with_id(
            "run_at_startup",
            t!("settings.run_at_startup"),
            true,
            run_at_startup,
            None,
        );
        let auto_cleanup_item = CheckMenuItem::with_id(
            "auto_cleanup",
            t!("settings.auto_cleanup"),
            true,
            auto_cleanup_enabled,
            None,
        );
        let toggle_window = MenuItem::with_id("toggle_window", t!("tray.hide_window"), true, None);
        let quit = MenuItem::with_id("quit", t!("tray.quit"), true, None);
        let menu = Menu::new();
        menu.append(&optimize)?;
        menu.append(&run_at_startup_item)?;
        menu.append(&auto_cleanup_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&toggle_window)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let icon_frames = build_icon_frames()?;

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(t!("tray.tooltip", percent = "—"))
            .with_icon(icon_frames[0].clone())
            .build()?;

        Ok(Self {
            icon: tray_icon,
            icon_frames,
            optimize,
            run_at_startup: run_at_startup_item,
            auto_cleanup: auto_cleanup_item,
            toggle_window,
            quit,
            menu_state: TrayMenuState::new(
                rust_i18n::locale().as_ref(),
                true,
                run_at_startup,
                if auto_cleanup_enabled {
                    AutoCleanupStatus::Monitoring
                } else {
                    AutoCleanupStatus::Disabled
                },
            ),
            tooltip: None,
            spin: None,
        })
    }

    pub(crate) fn start_spin(&mut self, cx: &gpui_kit::App) {
        // 直接在托盘窗口所属的 GPUI 前台线程更新，阻塞时不积压过期帧。
        let icon = self.icon.clone();
        let frames = self.icon_frames.clone();
        self.spin = Some(cx.spawn(async move |_| {
            for frame in frames.iter().cycle().skip(1) {
                Timer::after(Duration::from_millis(SPIN_STEP_MS)).await;
                let _ = icon.set_icon(Some(frame.clone()));
            }
        }));
    }

    pub(crate) fn stop_spin(&mut self) {
        self.spin.take();
        let _ = self.icon.set_icon(Some(self.icon_frames[0].clone()));
    }

    pub(crate) fn set_startup_state(&self, checked: bool, enabled: bool) {
        sync_startup_item(&self.run_at_startup, checked, enabled);
    }

    pub(crate) fn sync_display(
        &mut self,
        physical: &MemorySection,
        virtual_mem: &MemorySection,
        system_working_set: Option<&SystemWorkingSet>,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup: AutoCleanupStatus,
    ) {
        let tooltip = format_memory_tooltip(physical, virtual_mem, system_working_set);
        if self.tooltip.as_ref() != Some(&tooltip) && self.icon.set_tooltip(Some(&tooltip)).is_ok()
        {
            self.tooltip = Some(tooltip);
        }

        if !self.menu_state.changed(
            rust_i18n::locale().as_ref(),
            window_visible,
            run_at_startup,
            auto_cleanup,
        ) {
            return;
        }
        self.optimize.set_text(t!("tray.optimize"));
        self.quit.set_text(t!("tray.quit"));
        self.run_at_startup.set_text(t!("settings.run_at_startup"));
        self.run_at_startup.set_checked(run_at_startup);
        self.auto_cleanup.set_text(match auto_cleanup {
            AutoCleanupStatus::Disabled | AutoCleanupStatus::Monitoring => {
                t!("settings.auto_cleanup")
            }
            AutoCleanupStatus::NoAreas => t!("tray.auto_cleanup_no_areas"),
            AutoCleanupStatus::MonitorFailed => t!("tray.auto_cleanup_failed"),
            AutoCleanupStatus::ThresholdOnly => t!("tray.auto_cleanup_threshold_only"),
        });
        self.auto_cleanup
            .set_checked(auto_cleanup != AutoCleanupStatus::Disabled);
        self.toggle_window.set_text(if window_visible {
            t!("tray.hide_window")
        } else {
            t!("tray.show_window")
        });
    }
}

fn build_icon_frames() -> anyhow::Result<[Icon; 4]> {
    let (frames, _) = TRAY_RGBA.as_chunks::<FRAME_BYTES>();
    let icon =
        |index: usize| Icon::from_rgba(frames[index].to_vec(), TRAY_ICON_SIZE, TRAY_ICON_SIZE);
    Ok([icon(0)?, icon(1)?, icon(2)?, icon(3)?])
}

pub fn format_memory_tooltip(
    physical: &MemorySection,
    virtual_mem: &MemorySection,
    system_working_set: Option<&SystemWorkingSet>,
) -> String {
    format!(
        "{}\n{}\n{}",
        t!("tray.tooltip", percent = physical.percent_label()),
        t!(
            "tray.tooltip_virtual",
            percent = virtual_mem.percent_label()
        ),
        t!(
            "tray.tooltip_system_working_set",
            current = system_working_set
                .map(|value| crate::memory::MemoryStatus::format_bytes(value.current))
                .unwrap_or_else(|| "—".into()),
        ),
    )
}

fn install_event_handlers(tx: Sender<TrayCommand>) {
    TrayIconEvent::set_event_handler(Some({
        let tx = tx.clone();
        move |event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => {
                let _ = tx.try_send(TrayCommand::ActivateWindow);
            }
            TrayIconEvent::Enter { .. } => {
                let _ = tx.try_send(TrayCommand::RefreshTooltip);
            }
            _ => {}
        }
    }));

    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let _ = tx.try_send(TrayCommand::MenuAction(event.id().0.clone()));
    })));
}

pub fn dispatch_command(
    app: &mut MemoryCleanerApp,
    command: TrayCommand,
    cx: &mut gpui_kit::Context<MemoryCleanerApp>,
) {
    match command {
        TrayCommand::ActivateWindow => app.activate_window(cx),
        TrayCommand::RefreshTooltip => {
            app.refresh_memory();
            app.sync_tray();
        }
        TrayCommand::Optimize => app.run_optimize(cx),
        TrayCommand::MemoryPressure(id, since) => {
            if app.is_current_monitor(id) {
                app.memory_pressure_changed(since, cx);
            }
        }
        TrayCommand::MemoryMonitorFailed(id) => {
            if app.is_current_monitor(id) {
                app.memory_monitor_failed(cx);
            }
        }
        TrayCommand::MenuAction(action) => app.handle_tray_action(&action, cx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::with_locale;
    use crate::memory::MemorySection;

    fn section(title: &str, percent: f32) -> MemorySection {
        MemorySection {
            title: title.into(),
            total: 16 * 1024 * 1024 * 1024,
            used: 8 * 1024 * 1024 * 1024,
            avail: 8 * 1024 * 1024 * 1024,
            used_percent: percent,
        }
    }

    #[test]
    fn format_memory_tooltip_includes_virtual_memory_zh() {
        with_locale("zh-CN", || {
            let physical = section("物理内存", 46.0);
            let virtual_mem = section("提交内存", 86.0);
            let working_set = SystemWorkingSet {
                current: 128 * 1024 * 1024,
                peak: 256 * 1024 * 1024,
            };
            let tooltip = format_memory_tooltip(&physical, &virtual_mem, Some(&working_set));
            assert_eq!(
                tooltip,
                "物理内存: 46%\n提交内存: 86%\n系统工作集: 128.00 MB"
            );
        });
    }

    #[test]
    fn format_memory_tooltip_includes_virtual_memory_en() {
        with_locale("en", || {
            let physical = section("Physical Memory", 46.0);
            let virtual_mem = section("Virtual Memory", 86.0);
            let working_set = SystemWorkingSet {
                current: 128 * 1024 * 1024,
                peak: 256 * 1024 * 1024,
            };
            let tooltip = format_memory_tooltip(&physical, &virtual_mem, Some(&working_set));
            assert_eq!(
                tooltip,
                "Physical: 46%\nCommitted: 86%\nSystem working set: 128.00 MB"
            );
        });
    }

    #[test]
    fn working_set_query_failure_preserves_other_tooltip_values() {
        with_locale("en", || {
            let tooltip = format_memory_tooltip(
                &section("Physical", 46.0),
                &section("Committed", 86.0),
                None,
            );
            assert_eq!(
                tooltip,
                "Physical: 46%\nCommitted: 86%\nSystem working set: —"
            );
        });
    }

    #[test]
    fn failed_startup_update_restores_native_check_even_if_setting_did_not_change() {
        let item = CheckMenuItem::new("startup", true, false, None);
        item.set_checked(true);
        sync_startup_item(&item, false, false);
        assert!(!item.is_checked());
        assert!(!item.is_enabled());
        sync_startup_item(&item, false, true);
        assert!(!item.is_checked());
        assert!(item.is_enabled());
        sync_startup_item(&item, true, true);
        assert!(item.is_checked());
    }

    #[test]
    fn tray_menu_state_changes_for_locale_visibility_or_checks() {
        use AutoCleanupStatus::*;
        let mut state = TrayMenuState::new("en", true, false, Disabled);
        assert!(!state.changed("en", true, false, Disabled));
        assert!(state.changed("en", false, false, Disabled));
        assert!(state.changed("en", false, true, Disabled));
        assert!(state.changed("en", false, true, Monitoring));
        assert!(state.changed("en", false, true, NoAreas));
        assert!(state.changed("en", false, true, MonitorFailed));
        assert!(state.changed("en", false, true, ThresholdOnly));
        assert!(state.changed("zh-CN", false, true, ThresholdOnly));
        assert!(!state.changed("zh-CN", false, true, ThresholdOnly));
    }

    #[test]
    fn tray_animation_rotates_the_scaled_icon_clockwise() {
        let (frames, _) = TRAY_RGBA.as_chunks::<FRAME_BYTES>();
        let side = TRAY_ICON_SIZE as usize;
        assert_eq!(side, 32);
        for pair in frames.windows(2) {
            let (before, _) = pair[0].as_chunks::<4>();
            let (after, _) = pair[1].as_chunks::<4>();
            for (i, pixel) in before.iter().enumerate() {
                let (x, y) = (i % side, i / side);
                assert_eq!(after[x * side + side - 1 - y], *pixel);
            }
        }
    }
}
