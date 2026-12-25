#![windows_subsystem = "windows"]

use gpui_kit::{actions, *};

use memory_cleaner::{
    app::{self, AppEntityHolder},
    locale, log_msg,
    settings::Settings,
    tray::Tray,
    win32,
};

actions!(wmc_gpui, [Quit]);

gpui_kit::assets::icon_assets!(
    AppIcons,
    [
        ALargeSmall,
        Bell,
        ChartPie,
        ChevronDown,
        ChevronUp,
        CircleX,
        Cpu,
        Globe,
        HardDrive,
        Inbox,
        MemoryStick,
        Minimize,
        Play,
        Settings,
        Settings2,
        Star,
        WindowClose,
        WindowMinimize,
        // 复选框、弹窗、加载指示器与菜单内部按路径加载的图标。
        Check,
        Minus,
        Close,
        Loader,
        ChevronLeft,
        ChevronRight,
        ExternalLink,
    ]
);

fn main() {
    // Windows 8 以下直接退出，不做后续工作。
    if !win32::os::is_supported() {
        win32::os::reject_unsupported();
        return;
    }

    // 触碰 UAC 前先唤醒已运行实例：同完整性级别启动可直接激活窗口，
    // 无需提权往返。
    if win32::single_instance::signal_existing_instance()
        == win32::single_instance::InstanceSignal::Signaled
    {
        return;
    }

    if win32::elevation::ensure_elevated() {
        return;
    }

    // 提权重启从这里进入；完整性已对齐后再发信号，然后抢互斥体。
    if win32::single_instance::signal_existing_instance()
        == win32::single_instance::InstanceSignal::Signaled
    {
        return;
    }

    let (command_tx, command_rx) = smol::channel::unbounded();
    if let Err(e) = win32::single_instance::ensure_single_instance(command_tx.clone()) {
        log_msg(&e.to_string());
        std::process::exit(0);
    }

    let settings = Settings::load();
    let launch_hidden = win32::startup::is_startup_launch();
    locale::apply(&settings);

    if let Err(e) = win32::notification::init() {
        log_msg(&format!("[notification] init failed: {e:#}"));
    }

    win32::hotkey::bind_command_sender(command_tx.clone());

    let tray = Tray::install(
        command_tx.clone(),
        settings.run_at_startup,
        settings.auto_cleanup_enabled,
    )
    .inspect_err(|e| log_msg(&format!("[tray] install failed: {e:#}")))
    .ok();

    let app = gpui_kit::application()
        .with_assets(AppIcons)
        .with_quit_mode(QuitMode::Explicit);

    app.run(move |cx| {
        gpui_kit::init(cx);

        cx.bind_keys([KeyBinding::new("alt-f4", Quit, None)]);
        cx.on_action(|_: &Quit, cx: &mut App| {
            let entity = cx
                .try_global::<AppEntityHolder>()
                .map(|holder| holder.0.clone());
            if let Some(entity) = entity {
                entity.update(cx, |app, _| app.save_settings_on_close());
            }
            cx.quit();
        });

        cx.spawn(async move |cx| {
            app::open_main_window(cx, settings, tray, command_tx, command_rx, launch_hidden)
                .await
                .expect("Failed to open window");
        })
        .detach();
    });
}
