use super::*;

pub fn window_size(expanded: bool) -> Size<Pixels> {
    size(px(WINDOW_WIDTH), px(window_height(expanded)))
}

/// 给定展开状态下的目标窗口高度。
pub fn window_height(expanded: bool) -> f32 {
    if expanded {
        crate::ui::layout::expanded_window_height(CONTENT_PADDING)
    } else {
        crate::ui::layout::collapsed_window_height(CONTENT_PADDING)
    }
}
pub fn window_min_size() -> Size<Pixels> {
    size(
        px(WINDOW_MIN_WIDTH),
        px(crate::ui::layout::collapsed_window_height(CONTENT_PADDING)),
    )
}

pub fn window_options(expanded: bool, cx: &App) -> WindowOptions {
    WindowOptions {
        titlebar: Some(TitleBar::title_bar_options()),
        window_bounds: Some(WindowBounds::centered(None, window_size(expanded), cx)),
        is_resizable: false,
        window_min_size: Some(window_min_size()),
        ..Default::default()
    }
}

pub struct AppEntityHolder(pub Entity<MemoryCleanerApp>);
impl Global for AppEntityHolder {}

pub async fn open_main_window(
    cx: &mut AsyncApp,
    settings: Settings,
    tray: Option<Tray>,
    command_tx: Sender<TrayCommand>,
    tray_rx: Receiver<TrayCommand>,
    launch_hidden: bool,
) -> Result<()> {
    let options = cx.update(|app| window_options(false, app));
    let (handle, app_entity) = cx
        .update(|cx| {
            gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(crate::version::APP_NAME);

                let app_entity = cx.new(|cx| {
                    MemoryCleanerApp::new(
                        window,
                        cx,
                        settings,
                        tray,
                        command_tx,
                        tray_rx,
                        launch_hidden,
                    )
                });
                let _ = win32::window::remove_maximize_button(window);
                crate::ui::theme::init_light_theme(window, cx);
                if !launch_hidden {
                    window.activate_window();
                }
                app_entity
            })
        })
        .await?;
    if launch_hidden {
        cx.update(|cx| {
            handle.update(cx, |_, window, cx| {
                app_entity.update(cx, |app, cx| {
                    app.destroy_window_to_tray(window, "startup", cx);
                    app.sync_tray();
                });
            })
        })?;
    }
    Ok(())
}

impl MemoryCleanerApp {
    pub(super) fn attach_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        launch_hidden: bool,
    ) {
        let expansion = if self.settings_expanded { 1.0 } else { 0.0 };
        self.anim_settings_expand.snap_to(expansion);
        self.current_window_height = self.animated_window_height();
        self.window = Some(window.window_handle());
        self.window_shown = !launch_hidden;

        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, gpui_app| {
            crate::log_msg("[close] on_window_should_close");
            let should_close = weak
                .update(gpui_app, |this, cx| {
                    this.request_close("should_close", window, cx)
                })
                .unwrap_or(true);

            if should_close {
                gpui_app.quit();
            }
            should_close
        });

        if self.settings.always_on_top
            && let Err(error) = win32::window::set_always_on_top(window, true)
        {
            crate::log_msg(&format!(
                "[window] set_always_on_top(true) failed: {error:#}"
            ));
        }

        self.sync_memory_refresh(cx);
    }

    /// 可见时共用界面采样；隐藏时只唤醒仍有工作的自动清理监视器。
    pub(super) fn sync_memory_refresh(&mut self, cx: &mut Context<Self>) {
        self.memory_refresh_task.take();
        let Some(mut delay) = self.memory_refresh_delay(Instant::now()) else {
            return;
        };
        self.memory_refresh_task = Some(cx.spawn(async move |this, cx| {
            loop {
                Timer::after(delay).await;
                let Ok(Some(next)) = this.update(cx, |app, cx| {
                    let visible = app.window_visible();
                    if visible && app.refresh_memory() {
                        cx.notify();
                        app.sync_tray();
                    }
                    let now = Instant::now();
                    app.poll_auto_cleanup(now, visible, cx);
                    app.memory_refresh_delay(now)
                }) else {
                    break;
                };
                delay = next;
            }
        }));
    }

    fn open_window(&mut self, cx: &mut Context<Self>) {
        if self.window.is_some() || self.window_opening {
            return;
        }

        self.window_opening = true;
        cx.spawn(async move |this, cx| {
            let entity = match this.upgrade() {
                Some(entity) => entity,
                None => return,
            };

            // 在创建窗口时读取 `settings_expanded`，而非 spawn 时。
            // 避免异步间隙内设置变更导致高度过时。
            let expanded = entity.update(cx, |app, _| app.settings_expanded);
            let options = cx.update(|app| window_options(expanded, app));
            let entity_for_window = entity.clone();
            let opened = cx
                .update(|cx| {
                    gpui_kit::open_window(options, cx, move |window, cx| {
                        entity_for_window.update(cx, |app, cx| {
                            app.refresh_memory_with_animation(false);
                            app.attach_window(window, cx, false);
                            app.window_opening = false;
                        });
                        window.set_window_title(crate::version::APP_NAME);
                        let _ = win32::window::remove_maximize_button(window);
                        crate::ui::theme::init_light_theme(window, cx);
                        window.activate_window();
                        entity_for_window.clone()
                    })
                })
                .await;

            if opened.is_err() {
                entity.update(cx, |app, _| {
                    app.window_opening = false;
                    app.window_shown = false;
                });
            } else {
                entity.update(cx, |app, _| app.sync_tray());
            }
        })
        .detach();
    }
    pub(super) fn window_visible(&self) -> bool {
        self.window.is_some() && self.window_shown
    }

    pub(crate) fn sync_tray(&mut self) {
        let window_visible = self.window_visible();
        let auto_cleanup = self.auto_cleanup_status();
        if let Some(tray) = &mut self.tray {
            tray.sync_display(
                &self.physical,
                &self.virtual_mem,
                self.system_working_set.as_ref(),
                window_visible,
                self.settings.run_at_startup,
                auto_cleanup,
            );
        }
    }

    pub(crate) fn queue_settings_save(&mut self, cx: &mut Context<Self>) {
        if self.settings.load_error.is_some() {
            return;
        }
        use std::sync::atomic::Ordering;
        let generation = self
            .settings_save_gen
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);

        cx.spawn(async move |this, cx| {
            Timer::after(SETTINGS_SAVE_DEBOUNCE).await;
            let Ok(Some((settings, current))) = this.update(cx, |app, _| {
                (app.settings_save_gen.load(Ordering::Relaxed) == generation)
                    .then(|| (app.settings.clone(), app.settings_save_gen.clone()))
            }) else {
                return;
            };
            let result =
                smol::unblock(move || settings.try_save_if_current(Some((&current, generation))))
                    .await;
            let _ = this.update(cx, |app, cx| {
                if app.settings_save_gen.load(Ordering::Relaxed) == generation {
                    app.settings_save_failed = result.is_err();
                    if let Err(error) = result {
                        crate::log_msg(&format!("[settings] save failed: {error}"));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn sync_anim_targets_from_sections(&mut self) {
        self.anim_dirty |= self.anim_physical.set_target(self.physical.used_percent)
            | self.anim_virtual.set_target(self.virtual_mem.used_percent);
    }

    fn snap_memory_rings(&mut self) {
        self.anim_physical.snap_to(self.physical.used_percent);
        self.anim_virtual.snap_to(self.virtual_mem.used_percent);
    }

    pub fn refresh_memory(&mut self) -> bool {
        self.refresh_memory_with_animation(true)
    }

    fn refresh_memory_with_animation(&mut self, animate: bool) -> bool {
        let system_working_set = SystemWorkingSet::query().ok();
        let working_set_changed = self.system_working_set != system_working_set;
        self.system_working_set = system_working_set;
        let (physical, virtual_mem) = query_sections();

        let changed = self.physical != physical || self.virtual_mem != virtual_mem;
        if changed {
            self.physical = physical;
            self.virtual_mem = virtual_mem;
        }
        if !animate {
            self.snap_memory_rings();
        } else if changed {
            self.sync_anim_targets_from_sections();
        }
        changed || working_set_changed
    }

    pub fn animated_optimize_percent(&self) -> f32 {
        self.anim_optimize.current
    }
    pub fn settings_expand_progress(&self) -> f32 {
        self.anim_settings_expand.current.clamp(0.0, 1.0)
    }
    pub fn settings_panel_visible(&self) -> bool {
        self.settings_expanded || self.settings_expand_progress() > SETTINGS_PANEL_VISIBLE_EPSILON
    }
    fn animated_window_height(&self) -> f32 {
        window_height(false) + settings_reveal_height() * self.settings_expand_progress()
    }
    fn resize_window_height(&mut self, window: &mut Window, height: f32) {
        let rounded = height.round();
        if (self.current_window_height - rounded).abs() >= 0.5 {
            window.resize(size(px(WINDOW_WIDTH), px(rounded)));
            self.current_window_height = rounded;
        }
    }

    /// 设置优化进度并启动动画循环。
    pub(super) fn set_optimize_percent(&mut self, value: f32) {
        self.anim_optimize.target = value;
        self.anim_dirty = true;
    }

    pub fn activate_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.window {
            match handle.update(cx, |_, window, _| -> Result<()> {
                crate::log_msg("[window] activate_window");
                win32::window::show_from_tray(window)?;
                window.activate_window();
                Ok(())
            }) {
                Ok(Ok(())) => {
                    self.window_shown = true;
                    self.refresh_memory_with_animation(false);
                    self.sync_memory_refresh(cx);
                    cx.notify();
                    self.sync_tray();
                    return;
                }
                Ok(Err(e)) => crate::log_msg(&format!("[window] show_from_tray failed: {e:#}")),
                Err(_) => crate::log_msg("[window] activate_window handle update failed"),
            }
            self.release_window_handle(cx, "activate_failed");
        }
        self.open_window(cx);
    }

    /// 销毁 `self.window` 引用的 GPUI 窗口并清除跟踪状态。
    /// 无句柄时也可调用（仍会重置 `window_shown` 并暂停循环）。
    fn release_window_handle(&mut self, cx: &mut Context<Self>, source: &str) {
        if let Some(handle) = self.window.take() {
            match handle.update(cx, |_, window, _| window.remove_window()) {
                Ok(()) => crate::log_msg(&format!("[window] release_window ok source={source}")),
                Err(_) => {
                    crate::log_msg(&format!("[window] release_window failed source={source}"))
                }
            }
        } else {
            crate::log_msg(&format!(
                "[window] release_window no handle source={source}"
            ));
        }
        self.window_shown = false;
        self.sync_memory_refresh(cx);
    }

    /// 移除 GPUI 窗口并丢弃句柄。`activate_window` 会经
    /// `open_window()` 重建。
    fn destroy_window_to_tray(
        &mut self,
        window: &mut Window,
        source: &str,
        cx: &mut Context<Self>,
    ) {
        window.remove_window();
        self.window = None;
        self.window_shown = false;
        self.sync_memory_refresh(cx);
        crate::log_msg(&format!("[close] hide_to_tray destroy ok source={source}"));
    }

    /// 使待处理快照失效，再同步保存最新设置。
    pub fn save_settings_on_close(&self) {
        self.settings_save_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.settings.load_error.is_none() {
            self.settings.save();
        }
    }

    pub fn request_close(
        &mut self,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        crate::log_msg(&format!(
            "[close] request_close source={source} close_to_tray={}",
            self.settings.close_to_notification_area
        ));
        self.save_settings_on_close();
        if self.settings.close_to_notification_area {
            self.destroy_window_to_tray(window, source, cx);
            self.sync_tray();
            false
        } else {
            true
        }
    }

    pub fn hide_to_tray(&mut self, cx: &mut Context<Self>) {
        self.release_window_handle(cx, "tray_menu");
        self.sync_tray();
    }

    pub fn toggle_settings_expanded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_expanded = !self.settings_expanded;
        let target = if self.settings_expanded { 1.0 } else { 0.0 };
        self.anim_settings_expand.set_target(target);
        self.anim_dirty = true;
        self.resize_window_height(window, self.animated_window_height());
        cx.notify();
    }

    /// 每帧推进全部活动动画（渲染驱动，随 vsync）。
    /// 若仍有动画在跑返回 `true`（由调用方请求下一帧）。
    pub(super) fn tick_animations(&mut self, window: &mut Window) -> bool {
        // 仅圆环几何在内存采样间过渡；数值标签
        // 用最新采样。事件与布局动画独立推进。
        if self.anim_dirty {
            let now = Instant::now();
            let dt = self
                .last_anim_tick
                .map(|t| now.saturating_duration_since(t).as_secs_f32())
                .unwrap_or(1.0 / 60.0);
            let still = self.anim_physical.tick_dt(dt)
                | self.anim_virtual.tick_dt(dt)
                | self.anim_optimize.tick_dt(dt)
                | self.anim_settings_expand.tick_dt(dt);
            self.anim_dirty = still;
            self.last_anim_tick = still.then_some(now);
        } else {
            self.last_anim_tick = None;
        }

        // 稳定时展开进度为 0/1，等于收起/展开高度；
        // 动画中则跟随实时进度。
        self.resize_window_height(window, self.animated_window_height());

        self.anim_dirty
    }
}
