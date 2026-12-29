use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use rust_i18n::t;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::memory::{MemorySection, SystemWorkingSet};
use crate::optimize::MemoryAreas;
use crate::settings::Settings;
use crate::system_metrics::CpuNetworkSnapshot;

const TRAY_ICON_SIZE: u32 = 32;
const SPIN_STEP_MS: u64 = 96;

// TrayIcon / muda 非 Send：仅主线程访问。
thread_local! {
    static TRAY: RefCell<Option<TrayState>> = const { RefCell::new(None) };
}

static CMD_TX: OnceLock<CommandTx> = OnceLock::new();
static SPIN_GENERATION: AtomicU32 = AtomicU32::new(0);
static SPIN_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);

const AREA_SPECS: &[(&str, MemoryAreas)] = &[
    ("area_working_set", MemoryAreas::WORKING_SET),
    ("area_system_file_cache", MemoryAreas::SYSTEM_FILE_CACHE),
    ("area_modified_page_list", MemoryAreas::MODIFIED_PAGE_LIST),
    ("area_standby_list", MemoryAreas::STANDBY_LIST),
    (
        "area_standby_list_low",
        MemoryAreas::STANDBY_LIST_LOW_PRIORITY,
    ),
    ("area_combined_page_list", MemoryAreas::COMBINED_PAGE_LIST),
    ("area_modified_file_cache", MemoryAreas::MODIFIED_FILE_CACHE),
];

const THRESHOLD_SPECS: &[(u32, &str)] = &[
    (0, "threshold_0"),
    (70, "threshold_70"),
    (80, "threshold_80"),
    (90, "threshold_90"),
    (95, "threshold_95"),
];

pub(crate) fn threshold_from_action(action: &str) -> Option<u32> {
    THRESHOLD_SPECS
        .iter()
        .find(|(_, id)| *id == action)
        .map(|(value, _)| *value)
}

pub(crate) fn area_from_action(action: &str) -> Option<MemoryAreas> {
    AREA_SPECS
        .iter()
        .find(|(id, _)| *id == action)
        .map(|(_, area)| *area)
}

#[derive(Debug)]
pub enum TrayCommand {
    RefreshTooltip,
    FallbackSample,
    Metrics(CpuNetworkSnapshot),
    Optimize,
    MemoryPressure {
        worker: thread::ThreadId,
        low_since: Option<Instant>,
    },
    MenuAction(String),
    SetSpinFrame {
        quarters: u32,
        generation: u32,
    },
    OptimizeFinished {
        source: Option<crate::auto_cleanup::AutoCleanupSource>,
        succeeded: bool,
        at: Instant,
    },
    Quit,
}

struct Inbox {
    wake: crate::win32::handle::OwnedWin32Handle,
    latest: Mutex<Option<CpuNetworkSnapshot>>,
}

impl Inbox {
    fn take_metrics(&self) -> Option<CpuNetworkSnapshot> {
        self.latest.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

/// 控制命令按序排队；采样只占一个槽位，不等待 UI 消费上一帧。
#[derive(Clone)]
pub struct CommandTx {
    tx: Sender<TrayCommand>,
    inbox: Weak<Inbox>,
}

impl CommandTx {
    pub fn send(&self, command: TrayCommand) -> Result<(), mpsc::SendError<TrayCommand>> {
        let Some(inbox) = self.inbox.upgrade() else {
            return Err(mpsc::SendError(command));
        };
        if let TrayCommand::Metrics(sample) = command {
            let mut latest = inbox.latest.lock().unwrap_or_else(|p| p.into_inner());
            if latest.replace(sample).is_some() {
                return Ok(());
            }
        } else {
            self.tx.send(command)?;
        }
        unsafe {
            let _ = windows::Win32::System::Threading::SetEvent(inbox.wake.raw());
        }
        Ok(())
    }
}

pub struct CommandRx {
    rx: Receiver<TrayCommand>,
    inbox: Arc<Inbox>,
}

/// 创建命令通道与主循环唤醒事件（auto-reset）。
pub fn command_channel() -> anyhow::Result<(CommandTx, CommandRx)> {
    use windows::Win32::System::Threading::CreateEventW;

    let (tx, rx) = mpsc::channel();
    let handle = unsafe { CreateEventW(None, false, false, None) }?;
    let inbox = Arc::new(Inbox {
        wake: unsafe { crate::win32::handle::OwnedWin32Handle::from_raw(handle) },
        latest: Mutex::new(None),
    });
    Ok((
        CommandTx {
            tx,
            inbox: Arc::downgrade(&inbox),
        },
        CommandRx { rx, inbox },
    ))
}

struct TrayState {
    icon: TrayIcon,
    tooltip: Option<String>,
    icon_frames: [tray_icon::Icon; 4],
    items: MenuItems,
}

struct MenuItems {
    optimize: MenuItem,
    quit: MenuItem,
    run_at_startup: CheckMenuItem,
    auto_cleanup: CheckMenuItem,
    notifications: CheckMenuItem,
    debug_logging: CheckMenuItem,
    cleanup_hotkey: CheckMenuItem,
    taskbar_window: CheckMenuItem,
    open_config: MenuItem,
    lang_auto: CheckMenuItem,
    lang_tw: CheckMenuItem,
    lang_zh: CheckMenuItem,
    lang_en: CheckMenuItem,
    thresholds: [CheckMenuItem; 5],
    areas: [CheckMenuItem; 7],
    sub_areas: Submenu,
    sub_auto: Submenu,
    sub_threshold: Submenu,
    sub_settings: Submenu,
    sub_language: Submenu,
}

fn with_tray_mut(f: impl FnOnce(&mut TrayState)) {
    TRAY.with(|cell| {
        if let Some(tray) = cell.borrow_mut().as_mut() {
            f(tray);
        }
    });
}

pub fn install(command_tx: CommandTx, settings: &Settings) -> anyhow::Result<()> {
    let _ = CMD_TX.set(command_tx.clone());
    MAIN_THREAD_ID.store(
        unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        Ordering::Relaxed,
    );

    let frame = |id| tray_icon::Icon::from_resource(id, Some((TRAY_ICON_SIZE, TRAY_ICON_SIZE)));
    let icon_frames = [frame(2)?, frame(3)?, frame(4)?, frame(5)?];
    let items = build_menu_items(settings);
    let menu = build_root_menu(&items);

    let icon = TrayIconBuilder::new()
        .with_tooltip(crate::version::APP_NAME)
        .with_icon(icon_frames[0].clone())
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;

    install_event_handlers(command_tx);

    TRAY.with(|cell| {
        *cell.borrow_mut() = Some(TrayState {
            icon,
            tooltip: None,
            icon_frames,
            items,
        });
    });
    sync_menu(settings);
    Ok(())
}

fn check_item(id: &str, text: impl AsRef<str>, checked: bool) -> CheckMenuItem {
    CheckMenuItem::with_id(id, text, true, checked, None)
}

fn build_menu_items(settings: &Settings) -> MenuItems {
    let areas_bits = settings.memory_areas();
    let areas = std::array::from_fn(|i| {
        let (id, area) = AREA_SPECS[i];
        check_item(id, t!(area.label_key()), areas_bits.contains(area))
    });

    let threshold = settings.auto_cleanup_threshold;
    let thresholds = std::array::from_fn(|i| {
        let (value, id) = THRESHOLD_SPECS[i];
        let label = if value == 0 {
            t!("tray.threshold_off").to_string()
        } else {
            format!("{value}%")
        };
        check_item(id, label, threshold == value)
    });

    MenuItems {
        optimize: MenuItem::with_id("optimize", t!("tray.optimize"), true, None),
        quit: MenuItem::with_id("quit", t!("tray.quit"), true, None),
        run_at_startup: check_item(
            "run_at_startup",
            t!("settings.run_at_startup"),
            settings.run_at_startup,
        ),
        auto_cleanup: check_item(
            "auto_cleanup",
            t!("settings.auto_cleanup"),
            settings.auto_cleanup_enabled,
        ),
        notifications: check_item(
            "notifications",
            t!("tray.notifications"),
            settings.show_optimization_notifications,
        ),
        debug_logging: check_item(
            "debug_logging",
            t!("settings.debug_logging"),
            settings.debug_logging,
        ),
        cleanup_hotkey: check_item(
            "cleanup_hotkey",
            t!("settings.cleanup_hotkey"),
            settings.cleanup_hotkey_enabled,
        ),
        taskbar_window: check_item(
            "taskbar_window",
            t!("settings.taskbar_window"),
            settings.show_taskbar_window,
        ),
        open_config: MenuItem::with_id("open_config", t!("tray.open_config"), true, None),
        lang_auto: check_item(
            "lang_auto",
            t!("settings.language_auto"),
            settings.language == "auto",
        ),
        lang_tw: check_item(
            "lang_tw",
            t!("settings.language_tw"),
            settings.language == "zh-TW",
        ),
        lang_zh: check_item(
            "lang_zh",
            t!("settings.language_zh"),
            settings.language == "zh-CN",
        ),
        lang_en: check_item(
            "lang_en",
            t!("settings.language_en"),
            settings.language == "en",
        ),
        thresholds,
        areas,
        sub_areas: Submenu::with_id("sub_areas", t!("tray.menu_areas"), true),
        sub_auto: Submenu::with_id("sub_auto", t!("tray.menu_auto_cleanup"), true),
        sub_threshold: Submenu::with_id("sub_threshold", t!("tray.menu_threshold"), true),
        sub_settings: Submenu::with_id("sub_settings", t!("tray.menu_settings"), true),
        sub_language: Submenu::with_id("sub_language", t!("settings.language"), true),
    }
}

fn build_root_menu(items: &MenuItems) -> Menu {
    let menu = Menu::new();
    let title = concat!("v", env!("CARGO_PKG_VERSION"));
    let _ = menu.append(&MenuItem::with_id("version", title, false, None));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&items.optimize);
    let _ = menu.append(&PredefinedMenuItem::separator());

    for area in &items.areas {
        let _ = items.sub_areas.append(area);
    }
    let _ = menu.append(&items.sub_areas);

    for th in &items.thresholds {
        let _ = items.sub_threshold.append(th);
    }
    let _ = items.sub_auto.append(&items.auto_cleanup);
    let _ = items.sub_auto.append(&items.sub_threshold);
    let _ = menu.append(&items.sub_auto);

    let _ = items.sub_language.append(&items.lang_auto);
    let _ = items.sub_language.append(&items.lang_tw);
    let _ = items.sub_language.append(&items.lang_zh);
    let _ = items.sub_language.append(&items.lang_en);
    let _ = items.sub_settings.append(&items.run_at_startup);
    let _ = items.sub_settings.append(&items.notifications);
    let _ = items.sub_settings.append(&items.debug_logging);
    let _ = items.sub_settings.append(&items.cleanup_hotkey);
    let _ = items.sub_settings.append(&items.taskbar_window);
    let _ = items.sub_settings.append(&items.sub_language);
    let _ = items.sub_settings.append(&items.open_config);
    let _ = menu.append(&items.sub_settings);

    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&items.quit);
    menu
}

pub fn sync_menu(settings: &Settings) {
    with_tray_mut(|tray| {
        let items = &tray.items;
        items.optimize.set_text(t!("tray.optimize"));
        items.quit.set_text(t!("tray.quit"));
        items.sub_areas.set_text(t!("tray.menu_areas"));
        items.sub_auto.set_text(t!("tray.menu_auto_cleanup"));
        items.sub_threshold.set_text(t!("tray.menu_threshold"));
        items.sub_settings.set_text(t!("tray.menu_settings"));
        items.sub_language.set_text(t!("settings.language"));
        items.open_config.set_text(t!("tray.open_config"));

        items.run_at_startup.set_text(t!("settings.run_at_startup"));
        items.run_at_startup.set_checked(settings.run_at_startup);

        items.auto_cleanup.set_text(t!("settings.auto_cleanup"));
        items
            .auto_cleanup
            .set_checked(settings.auto_cleanup_enabled);

        items.notifications.set_text(notification_label());
        items
            .notifications
            .set_checked(settings.show_optimization_notifications);

        items.debug_logging.set_text(t!("settings.debug_logging"));
        items.debug_logging.set_checked(settings.debug_logging);

        items.cleanup_hotkey.set_text(t!("settings.cleanup_hotkey"));
        items
            .cleanup_hotkey
            .set_checked(settings.cleanup_hotkey_enabled);

        items.taskbar_window.set_text(t!("settings.taskbar_window"));
        items
            .taskbar_window
            .set_checked(settings.show_taskbar_window);

        items.lang_auto.set_text(t!("settings.language_auto"));
        items.lang_tw.set_text(t!("settings.language_tw"));
        items.lang_zh.set_text(t!("settings.language_zh"));
        items.lang_en.set_text(t!("settings.language_en"));
        items.lang_auto.set_checked(settings.language == "auto");
        items.lang_tw.set_checked(settings.language == "zh-TW");
        items.lang_zh.set_checked(settings.language == "zh-CN");
        items.lang_en.set_checked(settings.language == "en");

        let th = settings.auto_cleanup_threshold;
        for (i, item) in items.thresholds.iter().enumerate() {
            let (value, _) = THRESHOLD_SPECS[i];
            if value == 0 {
                item.set_text(t!("tray.threshold_off"));
            } else {
                item.set_text(format!("{value}%"));
            }
            item.set_checked(th == value);
        }

        let areas = settings.memory_areas();
        for (i, item) in items.areas.iter().enumerate() {
            let (_, area) = AREA_SPECS[i];
            item.set_text(t!(area.label_key()));
            item.set_checked(areas.contains(area));
        }
    });
}

pub fn sync_tooltip(
    physical: &MemorySection,
    virtual_mem: &MemorySection,
    system_working_set: Option<&SystemWorkingSet>,
    cpu_network: &CpuNetworkSnapshot,
) {
    let tooltip = format_memory_tooltip(physical, virtual_mem, system_working_set, cpu_network);
    with_tray_mut(|tray| {
        if tray.tooltip.as_ref() != Some(&tooltip) && tray.icon.set_tooltip(Some(&tooltip)).is_ok()
        {
            tray.tooltip = Some(tooltip);
        }
    });
}

pub fn apply_spin_frame(quarters: u32, generation: u32) {
    if SPIN_GENERATION.load(Ordering::Relaxed) != generation {
        return;
    }
    with_tray_mut(|tray| {
        let frame = &tray.icon_frames[(quarters % 4) as usize];
        let _ = tray.icon.set_icon(Some(frame.clone()));
    });
}

pub fn stop_spin() {
    let generation = SPIN_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    SPIN_ACTIVE.store(false, Ordering::Relaxed);
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(TrayCommand::SetSpinFrame {
            quarters: 0,
            generation,
        });
    }
}

pub fn start_spin() {
    if SPIN_ACTIVE.swap(true, Ordering::Relaxed) {
        return;
    }
    let generation = SPIN_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    if thread::Builder::new()
        .name("tray-icon-spin".into())
        .spawn(move || {
            let mut quarters = 0u32;
            loop {
                if SPIN_GENERATION.load(Ordering::Relaxed) != generation {
                    break;
                }
                if let Some(tx) = CMD_TX.get() {
                    let _ = tx.send(TrayCommand::SetSpinFrame {
                        quarters,
                        generation,
                    });
                }
                quarters = quarters.wrapping_add(1);
                thread::sleep(Duration::from_millis(SPIN_STEP_MS));
            }
        })
        .is_err()
    {
        SPIN_ACTIVE.store(false, Ordering::Relaxed);
    }
}

pub fn format_memory_tooltip(
    physical: &MemorySection,
    virtual_mem: &MemorySection,
    system_working_set: Option<&SystemWorkingSet>,
    cpu_network: &CpuNetworkSnapshot,
) -> String {
    let mut lines = vec![t!("tray.tooltip", percent = physical.percent_label()).to_string()];
    lines.push(
        t!(
            "tray.tooltip_virtual",
            percent = virtual_mem.percent_label()
        )
        .to_string(),
    );
    lines.push(
        t!(
            "tray.tooltip_system_working_set",
            current = system_working_set
                .map(|value| crate::memory::MemoryStatus::format_bytes(value.current))
                .unwrap_or_else(|| "—".into()),
        )
        .to_string(),
    );
    lines.push(t!("tray.tooltip_cpu", percent = cpu_network.cpu_label()).to_string());
    lines.push(
        t!(
            "tray.tooltip_network",
            down = cpu_network.download_label(),
            up = cpu_network.upload_label()
        )
        .to_string(),
    );
    lines.join("\n")
}

fn notification_label() -> String {
    if crate::win32::notification::blocked_by_windows() {
        t!("notification.blocked").to_string()
    } else {
        t!("tray.notifications").to_string()
    }
}

fn install_event_handlers(tx: CommandTx) {
    TrayIconEvent::set_event_handler(Some({
        let tx = tx.clone();
        move |event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => {
                let _ = tx.send(TrayCommand::Optimize);
            }
            // tray-icon dispatches this on the tray thread before showing its native menu.
            TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } => {
                let label = notification_label();
                with_tray_mut(|tray| tray.items.notifications.set_text(label));
            }
            TrayIconEvent::Enter { .. } => {
                let _ = tx.send(TrayCommand::RefreshTooltip);
            }
            _ => {}
        }
    }));

    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let _ = tx.send(TrayCommand::MenuAction(event.id().0.clone()));
    })));
}

pub fn request_quit() {
    let tid = MAIN_THREAD_ID.load(Ordering::Relaxed);
    if tid == 0 {
        return;
    }
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
            tid,
            windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(0),
        );
    }
}

/// 主线程：泵消息并处理命令（托盘 API 不可跨线程）。
///
/// 正常时无限等待；仅在需要同步采样时为等待设置截止时间。
pub fn run_loop<F>(commands: CommandRx, fallback_interval: Option<Duration>, mut on_command: F)
where
    F: FnMut(TrayCommand),
{
    use windows::Win32::System::Threading::INFINITE;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
    };

    let handles = [commands.inbox.wake.raw()];
    let next_deadline = || fallback_interval.map(|period| Instant::now() + period);
    let mut deadline = next_deadline();

    loop {
        let mut refresh = None;
        while let Ok(command) = commands.rx.try_recv() {
            match command {
                TrayCommand::RefreshTooltip => refresh = Some(command),
                TrayCommand::Quit => {
                    on_command(command);
                    return;
                }
                other => on_command(other),
            }
        }
        if let Some(sample) = commands.inbox.take_metrics() {
            refresh = Some(TrayCommand::Metrics(sample));
        }
        // 其他消息不能推迟采样。菜单关闭后只补一次，不追赶错过的帧。
        if deadline.is_some_and(|at| Instant::now() >= at) {
            if !matches!(refresh, Some(TrayCommand::Metrics(_))) {
                refresh = Some(TrayCommand::FallbackSample);
            }
            deadline = next_deadline();
        }
        if let Some(command) = refresh {
            on_command(command);
        }

        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).into() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }

        let timeout = deadline.map_or(INFINITE, |at| {
            at.saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000) as u32
        });
        let _ = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_menu_action_maps_to_one_choice() {
        for &(id, area) in AREA_SPECS {
            assert_eq!(area_from_action(id), Some(area));
            assert_eq!(threshold_from_action(id), None);
        }
        for &(value, id) in THRESHOLD_SPECS {
            assert_eq!(threshold_from_action(id), Some(value));
            assert_eq!(area_from_action(id), None);
        }
        assert_eq!(threshold_from_action("threshold_999"), None);
        assert_eq!(area_from_action("area_unknown"), None);
    }

    use super::*;
    use crate::locale::with_locale;

    #[test]
    fn paused_consumer_gets_latest_sample_without_delaying_control_commands() {
        let (tx, commands) = command_channel().unwrap();
        for i in 0..1_000 {
            tx.send(TrayCommand::Metrics(CpuNetworkSnapshot {
                download_bps: Some(i as f64),
                ..CpuNetworkSnapshot::unavailable()
            }))
            .unwrap();
            match i {
                1 => tx.send(TrayCommand::Optimize).unwrap(),
                500 => tx
                    .send(TrayCommand::MenuAction("threshold_90".into()))
                    .unwrap(),
                _ => {}
            }
        }
        assert!(matches!(commands.rx.try_recv(), Ok(TrayCommand::Optimize)));
        assert!(
            matches!(commands.rx.try_recv(), Ok(TrayCommand::MenuAction(action)) if action == "threshold_90")
        );
        assert!(matches!(
            commands.rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert_eq!(
            commands.inbox.take_metrics().unwrap().download_bps,
            Some(999.0)
        );
        assert!(commands.inbox.take_metrics().is_none());
        drop(commands);
        assert!(
            tx.send(TrayCommand::Metrics(CpuNetworkSnapshot::unavailable()))
                .is_err()
        );
        assert!(tx.send(TrayCommand::Quit).is_err());
    }

    #[test]
    fn occupied_hotkey_stays_unchecked_on_startup_and_on_menu_retry() {
        use crate::{runtime::Runtime, settings::tests::with_temp_appdata, win32::hotkey};
        use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};

        with_temp_appdata(|_| {
            let chord = ('A'..='Z')
                .map(|key| format!("Ctrl+Shift+{key}"))
                .find(|chord| {
                    let binding = hotkey::HotkeyBinding::parse(chord).unwrap();
                    unsafe {
                        RegisterHotKey(None, 1, binding.modifiers, binding.virtual_key.0 as u32)
                    }
                    .is_ok()
                })
                .expect("reserve a chord on the test thread");
            let settings = Settings {
                cleanup_hotkey: chord,
                auto_cleanup_enabled: false,
                show_taskbar_window: false,
                ..Default::default()
            };
            settings.try_save().unwrap();
            let (tx, _rx) = command_channel().unwrap();
            hotkey::bind_command_sender(tx.clone());
            install(tx.clone(), &settings).unwrap();
            let (mut runtime, _) = Runtime::start(settings, tx);
            let checked = || {
                TRAY.with(|cell| {
                    cell.borrow()
                        .as_ref()
                        .unwrap()
                        .items
                        .cleanup_hotkey
                        .is_checked()
                })
            };
            assert!(!checked());

            let mut disk = Settings::load();
            disk.cleanup_hotkey_enabled = false;
            disk.try_save().unwrap();
            let mut toggle =
                || runtime.handle_command(TrayCommand::MenuAction("cleanup_hotkey".into()));
            toggle();
            assert!(!checked());
            assert!(!Settings::load().cleanup_hotkey_enabled);
            unsafe { UnregisterHotKey(None, 1) }.unwrap();
            toggle();
            assert!(checked());
            assert!(Settings::load().cleanup_hotkey_enabled);
            toggle();
            runtime.handle_command(TrayCommand::Quit);
            TRAY.with(|cell| cell.take());
        });
    }

    #[test]
    fn traditional_chinese_menu_has_one_selected_language() {
        use tray_icon::menu::ContextMenu;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetMenuState, GetMenuStringW, HMENU, MF_BYPOSITION, MF_DISABLED, MF_GRAYED,
        };

        crate::locale::with_locale("zh-TW", || {
            let settings = super::Settings {
                language: "zh-TW".into(),
                ..Default::default()
            };
            let items = super::build_menu_items(&settings);
            let root = super::build_root_menu(&items);
            let popup = HMENU(root.hpopupmenu() as _);
            let mut title = [0u16; 128];
            let len = unsafe { GetMenuStringW(popup, 0, Some(&mut title), MF_BYPOSITION) };
            assert_eq!(
                String::from_utf16_lossy(&title[..len as usize]),
                concat!("v", env!("CARGO_PKG_VERSION"))
            );
            let state = unsafe { GetMenuState(popup, 0, MF_BYPOSITION) };
            assert_ne!(state & (MF_DISABLED | MF_GRAYED).0, 0);
            assert_eq!(items.sub_language.items().len(), 4);
            assert_eq!(items.lang_tw.text(), "繁體中文（台灣）");
            assert!(items.lang_tw.is_checked());
            assert!(!items.lang_auto.is_checked());
            assert!(!items.lang_zh.is_checked());
            assert!(!items.lang_en.is_checked());
            assert_eq!(items.taskbar_window.text(), "工作列監控視窗");
            assert_eq!(items.optimize.text(), "立即清理");
        });
    }

    #[test]
    fn tooltip_lists_memory_cpu_and_network() {
        with_locale("en", || {
            let physical = MemorySection {
                title: "Physical".into(),
                total: 8 << 30,
                used: 4 << 30,
                avail: 4 << 30,
                used_percent: 50.0,
            };
            let virtual_mem = MemorySection {
                title: "Commit".into(),
                total: 16 << 30,
                used: 8 << 30,
                avail: 8 << 30,
                used_percent: 50.0,
            };
            let sws = SystemWorkingSet {
                current: 1 << 20,
                peak: 2 << 20,
            };
            let cpu = CpuNetworkSnapshot {
                cpu_percent: Some(12.0),
                download_bps: Some(1024.0),
                upload_bps: Some(512.0),
            };
            let tip = format_memory_tooltip(&physical, &virtual_mem, Some(&sws), &cpu);
            assert!(tip.contains("50%"));
            assert!(tip.contains("12%"));
        });
    }
}
