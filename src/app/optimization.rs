use super::*;

const MONITOR_RETRY_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct PendingLowMemory(Option<Instant>);

impl PendingLowMemory {
    fn ready(&self, busy: bool, retry: Duration, still_low: impl FnOnce() -> bool) -> bool {
        self.0.is_some() && !busy && retry.is_zero() && still_low()
    }

    fn completed(&mut self, started: Instant, succeeded: bool) {
        // 清理期间新到的压力仍需复查，不能让旧回调覆盖它。
        if succeeded && self.0.is_some_and(|since| since <= started) {
            self.0 = None;
        }
    }
}

fn step_delays(visible: bool) -> Option<(Duration, Duration)> {
    visible.then_some((Duration::from_millis(60), Duration::from_millis(100)))
}

async fn show_toast(title: std::borrow::Cow<'static, str>, body: String) {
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
        area: MemoryAreas,
        run: optimize::OptimizeStepFn,
        step_index: usize,
        total_steps: usize,
    ) -> Result<()> {
        let step_base = step_index as f32 / total_steps as f32;
        let step_span = 1.0 / total_steps as f32;

        let delays = this
            .update(cx, |app, cx| {
                app.optimize_step = t!("optimize.step", name = area.label()).into_owned();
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
        let area = MemoryAreas::MODIFIED_FILE_CACHE;

        let session = match smol::unblock(VolumeFlushSession::open).await {
            Ok(session) if session.is_empty() => {
                let _ = this.update(cx, |app, cx| {
                    app.optimize_step = t!("optimize.step", name = area.label()).into_owned();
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
                    app.optimize_step = t!("optimize.step", name = area.label()).into_owned();
                    app.set_optimize_percent((step_base + step_span) * 100.0);
                    cx.notify();
                });
                return Err(error);
            }
        };

        let volume_total = session.len();
        let mut report = optimize::VolumeFlushReport::default();

        for index in 0..volume_total {
            let volume_label = session.label(index);
            let sub_base = index as f32 / volume_total as f32;

            let _ = this.update(cx, |app, cx| {
                app.optimize_step = t!(
                    "optimize.step_with_progress",
                    name = area.label(),
                    volume = volume_label,
                    current = index + 1,
                    total = volume_total
                )
                .into_owned();
                app.set_optimize_percent((step_base + sub_base * step_span) * 100.0);
                cx.notify();
            });

            let session_for_flush = Arc::clone(&session);
            let flush_index = index;
            let flush_result = smol::unblock(move || session_for_flush.flush(flush_index)).await;
            report.record(volume_label, flush_result);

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
            self.sync_memory_refresh(cx);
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
        self.monitor_retry_at = Some(Instant::now() + MONITOR_RETRY_INTERVAL);
        self.sync_memory_refresh(cx);
        self.sync_tray();
        cx.notify();
    }

    fn auto_cleanup_active(&self) -> bool {
        self.settings.auto_cleanup_enabled && !self.settings.memory_areas().is_empty()
    }

    pub(crate) fn memory_pressure_changed(
        &mut self,
        since: Option<Instant>,
        cx: &mut Context<Self>,
    ) {
        self.pending_low_memory = PendingLowMemory(since);
        self.resume_pending_low_memory(cx);
    }

    fn resume_pending_low_memory(&mut self, cx: &mut Context<Self>) {
        self.try_low_memory_cleanup(Instant::now(), cx);
        self.sync_memory_refresh(cx);
    }

    fn try_low_memory_cleanup(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.pending_low_memory.ready(
            self.is_busy(),
            self.threshold_schedule.retry_delay(now),
            || self.low_memory_monitor.as_ref().is_some_and(|m| m.is_low()),
        ) {
            self.run_auto_cleanup(AutoCleanupSource::LowMemoryNotification, cx);
        }
    }

    fn run_auto_cleanup(&mut self, source: AutoCleanupSource, cx: &mut Context<Self>) {
        if crate::log::debug_enabled() {
            crate::log::write(&format!("[auto-cleanup] trigger: {}", source.log_label()));
        }
        self.run_optimize_from(source.into(), cx);
    }

    pub(super) fn memory_refresh_delay(&self, now: Instant) -> Option<Duration> {
        if self.window_visible() {
            return Some(MEMORY_REFRESH_INTERVAL);
        }
        if !self.auto_cleanup_active() {
            return None;
        }
        let monitor = self
            .monitor_retry_at
            .map(|at| at.saturating_duration_since(now));
        if self.is_busy() {
            return monitor;
        }
        let threshold = (self.settings.auto_cleanup_threshold > 0).then(|| {
            self.threshold_schedule
                .until_sampling(now)
                .max(MEMORY_REFRESH_INTERVAL)
        });
        let pressure = self.pending_low_memory.0.map(|_| {
            self.threshold_schedule
                .retry_delay(now)
                .max(MEMORY_REFRESH_INTERVAL)
        });
        [monitor, threshold, pressure].into_iter().flatten().min()
    }

    pub(super) fn poll_auto_cleanup(
        &mut self,
        now: Instant,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.auto_cleanup_active() {
            return;
        }
        if self.monitor_retry_at.is_some_and(|at| now >= at) {
            self.sync_low_memory_monitor();
            self.sync_tray();
            cx.notify();
        }
        self.try_low_memory_cleanup(now, cx);
        let threshold = self.settings.auto_cleanup_threshold;
        if self.is_busy()
            || threshold == 0
            || !self.threshold_schedule.until_sampling(now).is_zero()
        {
            return;
        }

        // 只计入定时采样；鼠标悬停、语言切换等刷新不能推进计数。
        let load = if visible {
            (!self.physical.is_unavailable()).then_some(self.physical.used_percent as u32)
        } else {
            MemoryStatus::query_load().ok()
        };
        if self.threshold_schedule.sample(now, load, threshold) {
            self.run_auto_cleanup(AutoCleanupSource::Threshold, cx);
        }
    }

    pub(super) fn sync_auto_cleanup_monitors(&mut self, cx: &mut Context<Self>) {
        self.sync_low_memory_monitor();
        self.sync_threshold_cleanup_monitor(cx);
        self.sync_tray();
    }

    fn sync_low_memory_monitor(&mut self) {
        self.monitor_retry_at = None;
        self.pending_low_memory = Default::default();
        self.low_memory_monitor.take();
        if !self.auto_cleanup_active() {
            return;
        }

        match win32::memory_notification::MemoryNotificationMonitor::start(self.command_tx.clone())
        {
            Ok(monitor) => self.low_memory_monitor = Some(monitor),
            Err(error) => {
                self.monitor_retry_at = Some(Instant::now() + MONITOR_RETRY_INTERVAL);
                crate::log_msg(&format!(
                    "[memory-notification] monitor start failed: {error:#}"
                ));
            }
        }
    }

    pub(super) fn sync_threshold_cleanup_monitor(&mut self, cx: &mut Context<Self>) {
        self.threshold_schedule.reset_samples();
        self.sync_memory_refresh(cx);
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
        self.threshold_schedule.reset_samples();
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
                    t!("notification.optimize_start_title"),
                    t!("notification.optimize_start_body").into_owned(),
                )
                .await;
            }

            let memory_before = MemoryStatus::query()
                .map_err(|error| {
                    crate::log_msg(&format!("[optimize] before sample failed: {error:#}"));
                    error
                })
                .ok();
            let mut completed = 0;
            let mut failed = MemoryAreas::empty();
            let mut failure_details = Vec::new();

            for (index, step) in steps.into_iter().enumerate() {
                let result = if step.area == MemoryAreas::MODIFIED_FILE_CACHE {
                    Self::run_modified_file_cache_step(this.clone(), cx, index, total).await
                } else {
                    Self::run_optimize_step(this.clone(), cx, step.area, step.run, index, total)
                        .await
                };
                match result {
                    Ok(()) => {
                        completed += 1;
                        if crate::log::debug_enabled() {
                            crate::log::write(&format!(
                                "[optimize] {} succeeded",
                                step.area.label()
                            ));
                        }
                    }
                    Err(error) => {
                        let detail = format!("{}: {error:#}", step.area.label());
                        if crate::log::debug_enabled() {
                            crate::log::write(&format!("[optimize] failed: {detail}"));
                        }
                        failure_details.push(detail);
                        failed.insert(step.area);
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
                    app.optimize_has_errors = !failed.is_empty();
                    app.optimize_status = build_cleanup_result_message(completed, failed, "");
                    app.optimize_result_timer = Some(Self::result_timer(cx, |app| {
                        app.optimize_status.clear();
                        app.optimize_has_errors = false;
                    }));
                    let mut history_entry = crate::settings::CleanupHistoryEntry::new(
                        source,
                        selected_areas,
                        completed as u32,
                        failure_details.len() as u32,
                        started_at.elapsed().as_millis() as u64,
                        memory_load_before,
                        memory_load_after,
                        avail_before,
                        avail_after,
                    );
                    history_entry.failure_details = failure_details;
                    history_entry.memory_sample_available = memory_sample_available;
                    app.threshold_schedule.record(started_at, &history_entry);
                    app.pending_low_memory.completed(started_at, completed > 0);
                    app.settings.record_cleanup(history_entry);
                    app.queue_settings_save(cx);
                    // 标题、正文在同一次 GPUI 更新中翻译；后台线程只负责发送。
                    let messages = cleanup_messages(
                        completed,
                        failed,
                        &effect_detail,
                        app.settings.show_optimization_notifications,
                        crate::log::debug_enabled(),
                    );
                    if let Some(line) = messages.log_line {
                        crate::log::write(&line);
                    }
                    app.sync_tray();
                    cx.notify();
                    app.resume_pending_low_memory(cx);
                    messages.toast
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
        self.threshold_schedule.reset_samples();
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
    use super::{
        CommitStatus, Duration, Instant, MemoryStatus, PendingLowMemory, ThresholdSchedule,
        sections_from_status, step_delays,
    };

    #[test]
    fn deferred_low_memory_survives_the_middle_band_and_a_late_completion() {
        let started = Instant::now();
        let low = started + Duration::from_millis(1);
        let mut pending = PendingLowMemory(Some(low));
        assert!(!pending.ready(true, Duration::ZERO, || true));
        pending.completed(started, true);
        assert!(!pending.ready(false, Duration::ZERO, || false));
        assert!(pending.ready(false, Duration::ZERO, || true));
        pending.completed(low, false);
        assert!(!pending.ready(false, Duration::from_secs(1), || true));
        assert!(pending.ready(false, Duration::ZERO, || true));
        pending.completed(low, true);
        assert!(!pending.ready(false, Duration::ZERO, || true));
    }

    #[test]
    fn recovery_cancels_pending_pressure_even_if_a_cleanup_fails_later() {
        let started = Instant::now();
        let mut pending = PendingLowMemory(None);
        pending.completed(started, false);
        assert!(!pending.ready(false, Duration::ZERO, || true));
    }

    #[test]
    fn unavailable_commit_does_not_hide_physical_usage_or_break_threshold_sampling() {
        let status = MemoryStatus {
            total_phys: 100,
            avail_phys: 10,
            memory_load: 90,
        };
        let (physical, commit) = sections_from_status(Some(status), None);
        assert_eq!(physical.percent_label(), "90%");
        assert!(commit.is_unavailable());
        let mut schedule = ThresholdSchedule::default();
        let now = Instant::now();
        let load = Some(physical.used_percent as u32);
        assert!(!schedule.sample(now, load, 80));
        assert!(schedule.sample(now + Duration::from_secs(5), load, 80));
        let (physical, commit) = sections_from_status(
            None,
            Some(CommitStatus {
                limit: 400,
                used: 100,
            }),
        );
        assert!(physical.is_unavailable());
        assert_eq!(commit.percent_label(), "25%");
    }

    #[test]
    fn hidden_window_skips_animation_only() {
        assert!(step_delays(false).is_none());
        let (before, after) = step_delays(true).unwrap();
        assert!(!before.is_zero() && !after.is_zero());
    }
}
