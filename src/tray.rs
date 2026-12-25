use std::time::Duration;

use image::{Rgba, RgbaImage, imageops};
use rust_i18n::t;
use smol::Timer;
use smol::channel::Sender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::app::MemoryCleanerApp;
use crate::auto_cleanup::AutoCleanupSource;
use crate::memory::{MemorySection, SystemWorkingSet};

/// 优化进行中每次旋转 90° 的间隔。
const SPIN_STEP_MS: u64 = 96;
/// 托盘帧已预缩放一次；动画绝不可再拷贝 512px 源图。
const TRAY_ICON_SIZE: u32 = 32;

struct TrayMenuState {
    locale: String,
    window_visible: bool,
    run_at_startup: bool,
    auto_cleanup_enabled: bool,
}

impl TrayMenuState {
    fn new(
        locale: &str,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup_enabled: bool,
    ) -> Self {
        Self {
            locale: locale.to_string(),
            window_visible,
            run_at_startup,
            auto_cleanup_enabled,
        }
    }

    /// 记录目标状态，并报告原生菜单文案是否需要更新。
    fn changed(
        &mut self,
        locale: &str,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup_enabled: bool,
    ) -> bool {
        if self.locale == locale
            && self.window_visible == window_visible
            && self.run_at_startup == run_at_startup
            && self.auto_cleanup_enabled == auto_cleanup_enabled
        {
            return false;
        }
        self.locale.clear();
        self.locale.push_str(locale);
        self.window_visible = window_visible;
        self.run_at_startup = run_at_startup;
        self.auto_cleanup_enabled = auto_cleanup_enabled;
        true
    }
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
    /// Windows 报告物理内存不足。
    LowMemory,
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

        let icon_frames = build_icon_frames(load_icon_source())?;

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
                auto_cleanup_enabled,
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

    pub(crate) fn sync_display(
        &mut self,
        physical: &MemorySection,
        virtual_mem: &MemorySection,
        system_working_set: Option<&SystemWorkingSet>,
        window_visible: bool,
        run_at_startup: bool,
        auto_cleanup_enabled: bool,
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
            auto_cleanup_enabled,
        ) {
            return;
        }
        self.optimize.set_text(t!("tray.optimize"));
        self.quit.set_text(t!("tray.quit"));
        self.run_at_startup.set_text(t!("settings.run_at_startup"));
        self.run_at_startup.set_checked(run_at_startup);
        self.auto_cleanup.set_text(t!("settings.auto_cleanup"));
        self.auto_cleanup.set_checked(auto_cleanup_enabled);
        self.toggle_window.set_text(if window_visible {
            t!("tray.hide_window")
        } else {
            t!("tray.show_window")
        });
    }
}

fn icon_from_rgba(frame: RgbaImage) -> anyhow::Result<Icon> {
    let (width, height) = frame.dimensions();
    Ok(Icon::from_rgba(frame.into_raw(), width, height)?)
}

fn build_icon_frames(source: RgbaImage) -> anyhow::Result<[Icon; 4]> {
    let right = icon_from_rgba(imageops::rotate90(&source))?;
    let inverted = icon_from_rgba(imageops::rotate180(&source))?;
    let left = icon_from_rgba(imageops::rotate270(&source))?;
    Ok([icon_from_rgba(source)?, right, inverted, left])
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

fn load_icon_source() -> RgbaImage {
    load_app_icon_rgba().unwrap_or_else(|_| fallback_icon_rgba())
}

fn load_app_icon_rgba() -> anyhow::Result<RgbaImage> {
    let png_data = include_bytes!("../App.png");
    let img = image::load_from_memory(png_data)?;
    Ok(img
        .resize(
            TRAY_ICON_SIZE,
            TRAY_ICON_SIZE,
            imageops::FilterType::Lanczos3,
        )
        .into_rgba8())
}

fn fallback_icon_rgba() -> RgbaImage {
    RgbaImage::from_fn(16, 16, |x, y| {
        let dx = x as f32 - 7.5;
        let dy = y as f32 - 7.5;
        if dx * dx + dy * dy < 49.0 {
            Rgba([39, 174, 96, 255])
        } else {
            Rgba([0; 4])
        }
    })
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
        TrayCommand::LowMemory => {
            app.run_auto_cleanup(AutoCleanupSource::LowMemoryNotification, cx)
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
    fn tray_menu_state_changes_for_locale_visibility_or_checks() {
        let mut state = TrayMenuState::new("en", true, false, false);
        assert!(!state.changed("en", true, false, false));
        assert!(state.changed("en", false, false, false));
        assert!(state.changed("en", false, true, false));
        assert!(state.changed("en", false, true, true));
        assert!(state.changed("zh-CN", false, true, true));
        assert!(!state.changed("zh-CN", false, true, true));
    }

    #[test]
    fn tray_animation_source_is_pre_scaled() {
        let source = load_icon_source();
        assert_eq!(source.dimensions(), (TRAY_ICON_SIZE, TRAY_ICON_SIZE));
        assert_eq!(source.len(), (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize);
    }
}
