use super::*;

#[derive(Default)]
pub(super) struct PendingLowMemory(bool);

impl PendingLowMemory {
    fn defer(&mut self) {
        self.0 = true;
    }

    fn take_if(&mut self, still_low: impl FnOnce() -> bool) -> bool {
        std::mem::take(&mut self.0) && still_low()
    }
}

fn step_delays(visible: bool) -> Option<(Duration, Duration)> {
    visible.then_some((Duration::from_millis(60), Duration::from_millis(100)))
}

async fn show_toast(title: String, body: String) {
    if let Err(e) = smol::unblock(move || win32::notification::show(&title, &body)).await {
        crate::log_msg(&format!("[notification] failed: {e:#}"));
    }
}

impl MemoryCleanerApp {
    fn result_timer(cx: &Context<Self>, clear: fn(&mut Self)) -> Task<()> {
        cx.spawn(async move |this, cx| {
            Timer::after(OPTIMIZE_RESULT_DISPLAY).await;
            let _ = this.update(cx, |app, cx| {
                clear(app);
                cx.notify();
            });
        })
    }

    pub fn handle_tray_action(&mut self, action: &str, cx: &mut Context<Self>) {
        match action {
            "optimize" => self.run_optimize(cx),
            "toggle_window" => {
                if self.window_visible() {
                    self.hide_to_tray(cx);
                } else {
                    self.activate_window(cx);
                }
            }
            "quit" => {
                self.save_settings_on_close();
                cx.quit();
            }
            "run_at_startup" => {
                self.set_run_at_startup(!self.settings.run_at_startup, cx);
            }
            "auto_cleanup" => {
                self.set_auto_cleanup_enabled(!self.settings.auto_cleanup_enabled, cx);
            }
            _ => {}
        }
        self.sync_tray();
    }

    pub fn start_background_tasks(
        &mut self,
        cx: &mut Context<Self>,
        tray_rx: Receiver<TrayCommand>,
    ) {
        self.sync_auto_cleanup_monitors(cx);

        // 托盘、热键与低内存通知命令在 GPUI 线程处理。
        cx.spawn(async move |this, cx| {
            while let Ok(command) = tray_rx.recv().await {
                if this
                    .update(cx, |app, cx| dispatch_command(app, command, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.is_refreshing_icon_cache || self.is_optimizing
    }

    async fn run_optimize_step(
        this: WeakEntity<Self>,
        cx: &mut AsyncApp,
        name: String,
        run: optimize::OptimizeStepFn,
        step_index: usize,
        total_steps: usize,
    ) -> Result<()> {
        let step_base = step_index as f32 / total_steps as f32;
        let step_span = 1.0 / total_steps as f32;

        let delays = this
            .update(cx, |app, cx| {
                app.optimize_step = t!("optimize.step", name = name.clone()).to_string();
                app.set_optimize_percent(step_base * 100.0);
                cx.notify();
                step_delays(app.window_visible())
            })
            .ok()
            .flatten();

        if let Some((before, _)) = delays {
            Timer::after(before).await;
        }

        let result = smol::unblock(run).await;

        if let Err(e) = &result {
            crate::log::write(&format!("[optimize] {name} failed: {e:#}"));
        }

        let _ = this.update(cx, |app, cx| {
            app.set_optimize_percent((step_base + step_span) * 100.0);
            cx.notify();
        });

        if let Some((_, after)) = delays {
            Timer::after(after).await;
        }
        result
    }

    async fn run_modified_file_cache_step(
        this: WeakEntity<Self>,
        cx: &mut AsyncApp,
        step_index: usize,
        total_steps: usize,
    ) -> Result<()> {
        use std::sync::Arc;

        use crate::win32::volume::{VolumeFlushSession, complete_volume_flush};

        let step_base = step_index as f32 / total_steps as f32;
        let step_span = 1.0 / total_steps as f32;
        let name = MemoryAreas::MODIFIED_FILE_CACHE.label();

        let session = match smol::unblock(VolumeFlushSession::open).await {
            Ok(session) if session.is_empty() => {
                let _ = this.update(cx, |app, cx| {
                    app.optimize_step = t!("optimize.step", name = name.clone()).to_string();
                    app.set_optimize_percent((step_base + step_span) * 100.0);
                    cx.notify();
                });
                return Ok(());
            }
            Ok(session) => Arc::new(session),
            Err(error) => {
                crate::log::write(&format!(
                    "[optimize] modified file cache volume enumeration failed: {error:#}"
                ));
                let _ = this.update(cx, |app, cx| {
                    app.optimize_step = t!("optimize.step", name = name.clone()).to_string();
                    app.set_optimize_percent((step_base + step_span) * 100.0);
                    cx.notify();
                });
                return Err(error);
            }
        };

        let volume_total = session.len();
        let mut report = optimize::VolumeFlushReport::default();

        for index in 0..volume_total {
            let volume_label = session.label(index).to_string();
            let sub_base = index as f32 / volume_total as f32;

            let _ = this.update(cx, |app, cx| {
                app.optimize_step = t!(
                    "optimize.step_with_progress",
                    name = name.clone(),
                    volume = volume_label.clone(),
                    current = (index + 1).to_string(),
                    total = volume_total.to_string()
                )
                .to_string();
                app.set_optimize_percent((step_base + sub_base * step_span) * 100.0);
                cx.notify();
            });

            let session_for_flush = Arc::clone(&session);
            let flush_index = index;
            let flush_result = smol::unblock(move || session_for_flush.flush(flush_index)).await;
            report.record(&volume_label, flush_result);

            let _ = this.update(cx, |app, cx| {
                app.set_optimize_percent(
                    (step_base + (index + 1) as f32 / volume_total as f32 * step_span) * 100.0,
                );
                cx.notify();
            });
        }

        complete_volume_flush(report)
    }

    pub(crate) fn auto_cleanup_status(&self) -> AutoCleanupStatus {
        AutoCleanupStatus::from_settings(&self.settings, self.low_memory_monitor.is_some())
    }

    pub(crate) fn retry_low_memory_monitor(&mut self, cx: &mut Context<Self>) {
        if self.auto_cleanup_status().can_retry() {
            self.sync_low_memory_monitor();
            self.sync_tray();
            cx.notify();
        }
    }

    // 切换开关或重试后，队列中可能还留有旧线程发出的消息。
    pub(crate) fn is_current_monitor(&self, id: std::thread::ThreadId) -> bool {
        self.low_memory_monitor
            .as_ref()
            .is_some_and(|monitor| monitor.owns_thread(id))
    }

    pub(crate) fn memory_monitor_failed(&mut self, cx: &mut Context<Self>) {
        self.pending_low_memory = Default::default();
        self.low_memory_monitor.take();
        self.sync_tray();
        cx.notify();
    }

    fn auto_cleanup_active(&self) -> bool {
        self.settings.auto_cleanup_enabled && !self.settings.memory_areas().is_empty()
    }

    pub fn run_auto_cleanup(&mut self, source: AutoCleanupSource, cx: &mut Context<Self>) {
        if !self.auto_cleanup_active() {
            return;
        }
        if self.is_busy() {
            if source == AutoCleanupSource::LowMemoryNotification {
                self.pending_low_memory.defer();
            }
            return;
        }

        if self.refresh_memory() {
            self.sync_tray();
        }
        crate::log::write(&format!("[auto-cleanup] trigger: {}", source.log_label()));
        self.run_optimize_from(source.into(), cx);
    }

    fn resume_pending_low_memory(&mut self, cx: &mut Context<Self>) {
        if self
            .pending_low_memory
            .take_if(|| self.low_memory_monitor.as_ref().is_some_and(|m| m.is_low()))
        {
            self.run_auto_cleanup(AutoCleanupSource::LowMemoryNotification, cx);
        }
    }

    /// 重新评估可配置阈值触发。`above_threshold_ticks`
    /// 在轮询间保留持续压力计数。
    fn poll_auto_cleanup(&mut self, above_threshold_ticks: &mut u32) -> Option<AutoCleanupSource> {
        let threshold = self.settings.auto_cleanup_threshold;
        if self.is_busy() {
            *above_threshold_ticks = 0;
            return None;
        }

        if MemoryStatus::query_load().is_ok_and(|load| load >= threshold) {
            *above_threshold_ticks = above_threshold_ticks.saturating_add(1);
        } else {
            *above_threshold_ticks = 0;
        }

        if threshold_trigger_due(
            *above_threshold_ticks,
            self.threshold_schedule.remaining(Instant::now()).is_zero(),
        ) {
            *above_threshold_ticks = 0;
            Some(AutoCleanupSource::Threshold)
        } else {
            None
        }
    }

    pub(super) fn sync_auto_cleanup_monitors(&mut self, cx: &mut Context<Self>) {
        self.sync_low_memory_monitor();
        self.sync_threshold_cleanup_monitor(cx);
        self.sync_tray();
    }

    fn sync_low_memory_monitor(&mut self) {
        self.pending_low_memory = Default::default();
        self.low_memory_monitor.take();
        if !self.auto_cleanup_active() {
            return;
        }

        match win32::memory_notification::MemoryNotificationMonitor::start(self.command_tx.clone())
        {
            Ok(monitor) => self.low_memory_monitor = Some(monitor),
            Err(error) => crate::log_msg(&format!(
                "[memory-notification] monitor start failed: {error:#}"
            )),
        }
    }

    pub(super) fn sync_threshold_cleanup_monitor(&mut self, cx: &mut Context<Self>) {
        self.threshold_cleanup_task.take();
        if !self.auto_cleanup_active() || self.settings.auto_cleanup_threshold == 0 {
            return;
        }

        let mut delay = self.threshold_schedule.poll_delay(Instant::now());
        self.threshold_cleanup_task = Some(cx.spawn(async move |this, cx| {
            let mut above_threshold_ticks = 0;
            loop {
                Timer::after(delay).await;
                let Ok(next_delay) = this.update(cx, |app, cx| {
                    if let Some(source) = app.poll_auto_cleanup(&mut above_threshold_ticks) {
                        app.run_auto_cleanup(source, cx);
                    }
                    app.threshold_schedule.poll_delay(Instant::now())
                }) else {
                    break;
                };
                delay = next_delay;
            }
        }));
    }

    pub fn run_optimize(&mut self, cx: &mut Context<Self>) {
        self.run_optimize_from(crate::settings::CleanupHistorySource::Manual, cx);
    }

    fn run_optimize_from(
        &mut self,
        source: crate::settings::CleanupHistorySource,
        cx: &mut Context<Self>,
    ) {
        if self.is_busy() {
            return;
        }

        self.optimize_result_timer.take();
        self.optimize_has_errors = false;
        let areas = self.settings.memory_areas();
        let steps = match optimize::step_plan(areas, &self.settings.excluded_processes) {
            Ok(s) if !s.is_empty() => s,
            _ => {
                self.optimize_status = t!("tooltip.select_areas").to_string();
                cx.notify();
                return;
            }
        };

        let selected_areas = areas.bits();
        let started_at = Instant::now();
        let total = steps.len();
        let notify = self.settings.show_optimization_notifications;
        self.is_optimizing = true;
        self.optimize_step = t!("button.cleanup_preparing").to_string();
        self.set_optimize_percent(0.0);
        self.optimize_status.clear();
        if let Some(tray) = &mut self.tray {
            tray.start_spin(cx);
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            if notify {
                show_toast(
                    t!("notification.optimize_start_title").to_string(),
                    t!("notification.optimize_start_body").to_string(),
                )
                .await;
            }

            let memory_before = MemoryStatus::query()
                .map_err(|error| {
                    crate::log_msg(&format!("[optimize] before sample failed: {error:#}"));
                    error
                })
                .ok();
            let mut completed = Vec::new();
            let mut errors = Vec::new();
            let mut failure_details = Vec::new();

            for (index, step) in steps.into_iter().enumerate() {
                let name = step.label;
                let result = if step.area == MemoryAreas::MODIFIED_FILE_CACHE {
                    Self::run_modified_file_cache_step(this.clone(), cx, index, total).await
                } else {
                    Self::run_optimize_step(this.clone(), cx, name.clone(), step.run, index, total)
                        .await
                };
                match result {
                    Ok(()) => {
                        completed.push(step.area);
                        crate::log::write(&format!("[optimize] {name} succeeded"));
                    }
                    Err(error) => {
                        let detail = format!("{name}: {error:#}");
                        failure_details.push(detail);
                        errors.push(step.area);
                    }
                }
            }
            let memory_after = MemoryStatus::query()
                .map_err(|error| {
                    crate::log_msg(&format!("[optimize] after sample failed: {error:#}"));
                    error
                })
                .ok();
            let memory_sample_available = memory_before.is_some() && memory_after.is_some();
            let (avail_before, memory_load_before) = memory_before
                .map(|sample| (sample.avail_phys, sample.memory_load))
                .unwrap_or_default();
            let (avail_after, memory_load_after) = memory_after
                .map(|sample| (sample.avail_phys, sample.memory_load))
                .unwrap_or_default();

            let notification = this
                .update(cx, |app, cx| {
                    let _ = app.refresh_memory();
                    let effect_detail = if memory_sample_available {
                        format_cleanup_effect(
                            avail_before,
                            avail_after,
                            memory_load_before,
                            memory_load_after,
                        )
                    } else {
                        t!("memory.unavailable").to_string()
                    };
                    app.optimize_step.clear();
                    app.is_optimizing = false;
                    app.set_optimize_percent(0.0);
                    app.anim_optimize.current = 0.0;
                    if let Some(tray) = &mut app.tray {
                        tray.stop_spin();
                    }
                    let completed = MemoryAreas::result_labels(&completed);
                    let errors = MemoryAreas::result_labels(&errors);
                    let completed_refs: Vec<&str> = completed.iter().map(|s| s.as_str()).collect();
                    let errors_refs: Vec<&str> = errors.iter().map(|s| s.as_str()).collect();
                    app.optimize_has_errors = !errors.is_empty();
                    app.optimize_status =
                        build_cleanup_result_message(&completed_refs, &errors_refs, "");
                    app.optimize_result_timer = Some(Self::result_timer(cx, |app| {
                        app.optimize_status.clear();
                        app.optimize_has_errors = false;
                    }));
                    let notification_status =
                        build_cleanup_result_message(&completed_refs, &errors_refs, &effect_detail);
                    let mut history_entry = crate::settings::CleanupHistoryEntry::new(
                        source,
                        selected_areas,
                        completed.len() as u32,
                        errors.len() as u32,
                        started_at.elapsed().as_millis() as u64,
                        memory_load_before,
                        memory_load_after,
                        avail_before,
                        avail_after,
                    );
                    history_entry.failure_details = failure_details;
                    history_entry.memory_sample_available = memory_sample_available;
                    if app.threshold_schedule.record(started_at, &history_entry) {
                        app.sync_threshold_cleanup_monitor(cx);
                    }
                    app.settings.record_cleanup(history_entry);
                    app.queue_settings_save(cx);
                    crate::log::write(&format!("[optimize] result: {notification_status}"));
                    app.sync_tray();
                    cx.notify();
                    let toast = if app.settings.show_optimization_notifications {
                        Some(crate::messages::cleanup_toast(
                            &completed_refs,
                            &errors_refs,
                            &effect_detail,
                        ))
                    } else {
                        None
                    };
                    app.resume_pending_low_memory(cx);
                    toast
                })
                .ok()
                .flatten();

            if let Some((title, body)) = notification {
                show_toast(title, body).await;
            }
        })
        .detach();
    }

    pub fn open_icon_cache_confirm_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }

        use gpui_kit::component::WindowExt;
        use gpui_kit::component::dialog::DialogButtonProps;

        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            alert
                .title(t!("icon_cache.confirm_title"))
                .description(t!("icon_cache.confirm_desc"))
                .button_props(
                    DialogButtonProps::default()
                        .ok_text(t!("icon_cache.confirm_action"))
                        .cancel_text(t!("dialog.cancel"))
                        .show_cancel(true),
                )
                .on_ok({
                    let weak = weak.clone();
                    move |_, _window, cx| {
                        let _ = weak.update(cx, |app, cx| app.run_icon_cache_refresh(cx));
                        true
                    }
                })
        });
    }

    pub fn run_icon_cache_refresh(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }

        self.icon_cache_result_timer.take();
        self.is_refreshing_icon_cache = true;
        self.icon_cache_status = t!("icon_cache.refreshing").to_string();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = smol::unblock(crate::icon_cache::refresh).await;
            let message = outcome.user_message();
            crate::log_msg(&format!("[icon_cache] {message}"));
            for failure in &outcome.failures {
                crate::log::write(&format!("[icon_cache] {failure}"));
            }

            let _ = this.update(cx, |app, cx| {
                app.is_refreshing_icon_cache = false;
                app.icon_cache_status = message;
                app.icon_cache_result_timer = Some(Self::result_timer(cx, |app| {
                    app.icon_cache_status.clear();
                }));
                app.resume_pending_low_memory(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::{PendingLowMemory, step_delays};

    #[test]
    fn pending_low_memory_is_coalesced_and_rechecked_once() {
        let mut pending = PendingLowMemory::default();
        assert!(!pending.take_if(|| panic!("no pending signal")));
        pending.defer();
        pending.defer();
        assert!(!pending.take_if(|| false));
        assert!(!pending.take_if(|| true));
        pending.defer();
        assert!(pending.take_if(|| true));
        assert!(!pending.take_if(|| true));
    }

    #[test]
    fn hidden_window_skips_animation_only() {
        assert!(step_delays(false).is_none());
        let (before, after) = step_delays(true).unwrap();
        assert!(!before.is_zero() && !after.is_zero());
    }
}
