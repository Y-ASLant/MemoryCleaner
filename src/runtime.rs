//! 无窗口运行时：设置、清理、自动清理与指标采样。

use std::borrow::Cow;
use std::thread;
use std::time::{Duration, Instant};

use rust_i18n::t;

use crate::auto_cleanup::{
    AUTO_CLEANUP_POLL_INTERVAL, AutoCleanupSource, CleanupTiming, threshold_trigger_due,
};
use crate::locale;
use crate::memory::{CommitStatus, MemorySection, MemoryStatus, SystemWorkingSet};
use crate::messages::{cleanup_messages, format_cleanup_effect};
use crate::optimize::{self, MemoryAreas};
use crate::settings::Settings;
use crate::system_metrics::{CpuNetworkSnapshot, SystemMetricsSampler};
use crate::tray::{self, CommandTx, TrayCommand};
use crate::win32;

const METRICS_INTERVAL: Duration = Duration::from_secs(1);
const MONITOR_RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub struct Runtime {
    settings: Settings,
    command_tx: CommandTx,
    metrics_sampler: Option<SystemMetricsSampler>,
    physical: MemorySection,
    virtual_mem: MemorySection,
    system_working_set: Option<SystemWorkingSet>,
    cpu_network: CpuNetworkSnapshot,
    is_optimizing: bool,
    cleanup_timing: CleanupTiming,
    above_threshold_ticks: u32,
    low_memory_monitor: Option<win32::memory_notification::MemoryNotificationMonitor>,
    monitor_retry_at: Option<Instant>,
    low_memory_pending: Option<Instant>,
    stopped: bool,
    last_threshold_sample: Option<Instant>,
}

impl Runtime {
    fn new(settings: Settings, command_tx: CommandTx) -> Self {
        let physical = MemorySection::unavailable(&t!("memory.physical"));
        let virtual_mem = MemorySection::unavailable(&t!("memory.virtual"));
        Self {
            settings,
            command_tx,
            metrics_sampler: None,
            physical,
            virtual_mem,
            system_working_set: None,
            cpu_network: CpuNetworkSnapshot::unavailable(),
            is_optimizing: false,
            cleanup_timing: CleanupTiming::default(),
            above_threshold_ticks: 0,
            low_memory_monitor: None,
            monitor_retry_at: None,
            low_memory_pending: None,
            stopped: false,
            last_threshold_sample: None,
        }
    }

    /// 仅指标线程启动失败时，主循环需要定时唤醒采样。
    pub fn start(settings: Settings, command_tx: CommandTx) -> (Self, Option<Duration>) {
        crate::log::set_debug_enabled(settings.debug_logging);
        let mut app = Self::new(settings, command_tx);
        let fallback = app.configure_metrics(spawn_metrics_loop(app.command_tx.clone()));
        app.refresh_stats();
        if app.settings.cleanup_hotkey_enabled && !app.sync_hotkey(true) {
            // 注册失败只影响本次运行，保留用户下次启动重试的偏好。
            app.settings.cleanup_hotkey_enabled = false;
        }
        app.sync_low_memory_monitor(Instant::now());
        app.sync_tray();

        (app, fallback)
    }

    fn configure_metrics(&mut self, worker: std::io::Result<()>) -> Option<Duration> {
        if let Err(error) = worker {
            crate::log_msg(&format!("[metrics] worker start failed: {error}"));
            self.metrics_sampler = Some(SystemMetricsSampler::new());
            Some(METRICS_INTERVAL)
        } else {
            None
        }
    }

    pub fn handle_command(&mut self, command: TrayCommand) {
        match command {
            TrayCommand::Quit => {
                self.shutdown();
                tray::request_quit();
            }
            TrayCommand::SetSpinFrame {
                quarters,
                generation,
            } => tray::apply_spin_frame(quarters, generation),
            TrayCommand::OptimizeFinished {
                source,
                succeeded,
                at,
            } => self.on_optimize_finished(source, succeeded, at),
            other => self.dispatch(other),
        }
    }

    fn dispatch(&mut self, command: TrayCommand) {
        match command {
            TrayCommand::Optimize => self.run_optimize(None),
            TrayCommand::RefreshTooltip | TrayCommand::FallbackSample | TrayCommand::Metrics(_) => {
                let periodic = matches!(
                    command,
                    TrayCommand::Metrics(_) | TrayCommand::FallbackSample
                );
                if let TrayCommand::Metrics(sample) = command {
                    self.cpu_network = sample;
                }
                self.sync_low_memory_monitor(Instant::now());
                if self.low_memory_pending.is_some() {
                    self.run_optimize(Some(AutoCleanupSource::LowMemoryNotification));
                }
                self.refresh_stats();
                if periodic
                    && self.sample_threshold(Instant::now(), self.physical.used_percent as u32)
                {
                    self.run_optimize(Some(AutoCleanupSource::Threshold));
                }
                self.sync_tray_tooltip();
                self.sync_taskbar_window();
            }
            TrayCommand::MemoryPressure { worker, low_since } => {
                // 关闭再打开后，队列里可能还有上一监视器的通知。
                if self
                    .low_memory_monitor
                    .as_ref()
                    .is_some_and(|m| m.worker_id() == Some(worker))
                {
                    self.low_memory_pending = low_since;
                    if low_since.is_some() {
                        self.run_optimize(Some(AutoCleanupSource::LowMemoryNotification));
                    }
                }
            }
            TrayCommand::MenuAction(action) => self.handle_menu_action(&action),
            TrayCommand::Quit
            | TrayCommand::SetSpinFrame { .. }
            | TrayCommand::OptimizeFinished { .. } => {}
        }
    }

    fn handle_menu_action(&mut self, action: &str) {
        match action {
            "optimize" => self.run_optimize(None),
            "quit" => {
                self.shutdown();
                tray::request_quit();
            }
            "run_at_startup" => {
                let next = !self.settings.run_at_startup;
                self.apply_run_at_startup(next);
            }
            "auto_cleanup" => {
                let next = !self.settings.auto_cleanup_enabled;
                self.settings.update(|s| s.auto_cleanup_enabled = next);
                self.reset_threshold();
                self.sync_low_memory_monitor(Instant::now());
            }
            "notifications" => {
                let next = !self.settings.show_optimization_notifications;
                self.settings
                    .update(|s| s.show_optimization_notifications = next);
            }
            "debug_logging" => {
                let next = !self.settings.debug_logging;
                crate::log::set_debug_enabled(next);
                self.settings.update(|s| s.debug_logging = next);
            }
            "cleanup_hotkey" => {
                let next = !self.settings.cleanup_hotkey_enabled;
                if self.sync_hotkey(next) {
                    self.settings.update(|s| s.cleanup_hotkey_enabled = next);
                }
            }
            "taskbar_window" => {
                let next = !self.settings.show_taskbar_window;
                self.settings.update(|s| s.show_taskbar_window = next);
                win32::taskbar_window::set_enabled(next);
            }
            "open_config" => open_config_dir(),
            "lang_auto" => self.set_language("auto"),
            "lang_tw" => self.set_language("zh-TW"),
            "lang_zh" => self.set_language("zh-CN"),
            "lang_en" => self.set_language("en"),
            other => {
                if let Some(threshold) = tray::threshold_from_action(other) {
                    self.set_threshold(threshold);
                } else if let Some(area) = tray::area_from_action(other) {
                    self.toggle_area(area);
                }
            }
        }
        self.sync_tray();
    }

    fn toggle_area(&mut self, area: MemoryAreas) {
        if self.is_optimizing {
            return;
        }
        let before = self.settings.memory_areas();
        let selected = !before.contains(area);
        // Apply the user's choice to both snapshots without replacing unrelated bits.
        self.settings.update(|s| {
            if selected {
                let conflict = match area {
                    MemoryAreas::STANDBY_LIST => MemoryAreas::STANDBY_LIST_LOW_PRIORITY,
                    MemoryAreas::STANDBY_LIST_LOW_PRIORITY => MemoryAreas::STANDBY_LIST,
                    _ => MemoryAreas::empty(),
                };
                s.memory_areas = (s.memory_areas & !conflict.bits()) | area.bits();
            } else {
                s.memory_areas &= !area.bits();
            }
        });
        if before.is_empty() != self.settings.memory_areas().is_empty() {
            self.reset_threshold();
            self.sync_low_memory_monitor(Instant::now());
        }
    }

    fn set_threshold(&mut self, threshold: u32) {
        if self.settings.auto_cleanup_threshold != threshold {
            self.reset_threshold();
        }
        self.settings.update(|s| {
            s.auto_cleanup_threshold = threshold;
            if threshold > 0 {
                s.auto_cleanup_enabled = true;
            }
        });
        self.sync_low_memory_monitor(Instant::now());
    }

    fn set_language(&mut self, language: &str) {
        self.settings
            .update(|s| language.clone_into(&mut s.language));
        locale::apply(&self.settings);
        self.refresh_stats();
    }

    fn apply_run_at_startup(&mut self, enabled: bool) {
        match win32::startup::set_enabled(enabled) {
            Ok(()) => self.settings.update(|s| s.run_at_startup = enabled),
            Err(error) => crate::log_msg(&format!("[startup] update failed: {error:#}")),
        }
    }

    fn sync_hotkey(&self, enabled: bool) -> bool {
        let chord = enabled.then_some(self.settings.cleanup_hotkey.as_str());
        if let Err(error) = win32::hotkey::sync(chord) {
            crate::log_msg(&format!("[hotkey] sync failed: {error:#}"));
            return false;
        }
        true
    }

    fn sync_low_memory_monitor(&mut self, now: Instant) {
        if !self.settings.auto_cleanup_enabled
            || self.stopped
            || self.settings.memory_areas().is_empty()
        {
            self.low_memory_monitor.take();
            self.monitor_retry_at = None;
            self.low_memory_pending = None;
            return;
        }
        // 不重启健康的监视器，否则会丢失等待高内存通知的状态。
        if self
            .low_memory_monitor
            .as_ref()
            .is_some_and(|monitor| !monitor.is_finished())
            || self.monitor_retry_at.is_some_and(|at| now < at)
        {
            return;
        }
        self.low_memory_monitor.take();
        self.low_memory_pending = None;
        self.monitor_retry_at = Some(now + MONITOR_RETRY_INTERVAL);
        match win32::memory_notification::MemoryNotificationMonitor::start(self.command_tx.clone())
        {
            Ok(monitor) => self.low_memory_monitor = Some(monitor),
            Err(error) => crate::log_msg(&format!(
                "[memory-notification] monitor start failed: {error:#}"
            )),
        }
    }

    fn shutdown(&mut self) {
        self.stopped = true;
        self.low_memory_monitor.take();
        win32::taskbar_window::shutdown();
    }

    fn refresh_stats(&mut self) {
        self.refresh_metrics();
        self.system_working_set = SystemWorkingSet::query().ok();
        (self.physical, self.virtual_mem) =
            sections_from_status(MemoryStatus::query().ok(), CommitStatus::query().ok());
    }

    fn refresh_metrics(&mut self) {
        let Some(sampler) = self.metrics_sampler.as_mut() else {
            return;
        };
        sampler.refresh();
        self.cpu_network = sampler.snapshot();
    }

    fn sync_tray_tooltip(&self) {
        tray::sync_tooltip(
            &self.physical,
            &self.virtual_mem,
            self.system_working_set.as_ref(),
            &self.cpu_network,
        );
    }

    fn sync_taskbar_window(&self) {
        if !self.settings.show_taskbar_window {
            return;
        }
        win32::taskbar_window::update(&self.physical, &self.cpu_network);
    }

    fn sync_tray(&self) {
        tray::sync_menu(&self.settings);
        self.sync_tray_tooltip();
        self.sync_taskbar_window();
    }

    fn can_optimize(&self, source: Option<AutoCleanupSource>, now: Instant) -> bool {
        if self.stopped || self.is_optimizing || !self.cleanup_timing.allows(source, now) {
            return false;
        }
        // 处于中间区间时暂缓，不丢弃请求。失败退避后同样要复查当前压力。
        source != Some(AutoCleanupSource::LowMemoryNotification)
            || (self.low_memory_pending.is_some()
                && self
                    .low_memory_monitor
                    .as_ref()
                    .is_some_and(|monitor| monitor.is_low()))
    }

    fn run_optimize(&mut self, source: Option<AutoCleanupSource>) {
        if !self.can_optimize(source, Instant::now()) {
            return;
        }
        let areas = self.settings.memory_areas();
        if let Some(source) = source {
            if !self.settings.auto_cleanup_enabled || areas.is_empty() {
                return;
            }
            if crate::log::debug_enabled() {
                crate::log::write(&format!("[auto-cleanup] trigger: {}", source.log_label()));
            }
        }
        let steps = match optimize::step_plan(areas) {
            Ok(steps) if !steps.is_empty() => steps,
            _ => {
                crate::log_msg(&t!("tooltip.select_areas"));
                return;
            }
        };

        let notify = self.settings.show_optimization_notifications;
        let command_tx = self.command_tx.clone();
        self.is_optimizing = true;
        tray::start_spin();

        let worker = thread::Builder::new()
            .name("optimize".into())
            .spawn(move || {
                if notify {
                    let (title, body) = cleanup_start_toast();
                    show_notification(&title, &body);
                }

                let memory_before = MemoryStatus::query().ok();
                let mut completed = 0;
                let mut failed = MemoryAreas::empty();

                for step in steps {
                    let result = (step.run)();
                    if crate::log::debug_enabled() {
                        let name = step.area.label();
                        match &result {
                            Ok(()) => crate::log::write(&format!("[optimize] {name} succeeded")),
                            Err(error) => {
                                crate::log::write(&format!("[optimize] {name} failed: {error:#}"));
                            }
                        }
                    }
                    if result.is_ok() {
                        completed += 1;
                    } else {
                        failed.insert(step.area);
                    }
                }

                let finished = cleanup_finished(source, completed);
                let debug = crate::log::debug_enabled();
                if notify || debug {
                    let memory_after = MemoryStatus::query().ok();
                    let messages = locale::with_current(|| {
                        let effect = match (memory_before, memory_after) {
                            (Some(before), Some(after)) => format_cleanup_effect(
                                before.avail_phys,
                                after.avail_phys,
                                before.memory_load,
                                after.memory_load,
                            ),
                            _ => t!("memory.unavailable").into_owned(),
                        };
                        cleanup_messages(completed, failed, &effect, notify, debug)
                    });
                    if let Some(line) = messages.log_line {
                        crate::log::write(&line);
                    }
                    if let Some((title, body)) = messages.toast {
                        show_notification(&title, &body);
                    }
                }

                tray::stop_spin();
                let _ = command_tx.send(finished);
            });
        if let Err(error) =
            check_worker_start(&mut self.is_optimizing, worker.map(drop), tray::stop_spin)
        {
            self.record_cleanup_result(source, false, Instant::now());
            crate::log_msg(&format!("[optimize] worker start failed: {error}"));
            if notify {
                show_notification(
                    &t!("notification.result_title"),
                    &t!("notification.worker_failed"),
                );
            }
        }
    }

    fn record_cleanup_result(
        &mut self,
        source: Option<AutoCleanupSource>,
        succeeded: bool,
        at: Instant,
    ) {
        self.cleanup_timing.record(source, succeeded, at);
        if succeeded {
            // 显示 Toast 时可能已进入下一轮低内存；只消费实际完成前的请求。
            if self.low_memory_pending.is_some_and(|since| since <= at) {
                self.low_memory_pending = None;
            }
            if source.is_some() {
                self.above_threshold_ticks = 0;
            }
        }
    }

    fn on_optimize_finished(
        &mut self,
        source: Option<AutoCleanupSource>,
        succeeded: bool,
        at: Instant,
    ) {
        self.is_optimizing = false;
        self.record_cleanup_result(source, succeeded, at);
        self.refresh_stats();
        self.sync_tray_tooltip();
        self.sync_taskbar_window();
    }

    fn reset_threshold(&mut self) {
        self.above_threshold_ticks = 0;
        self.last_threshold_sample = None;
    }

    /// Every dip breaks the streak; only high readings are spaced five seconds apart.
    fn sample_threshold(&mut self, now: Instant, load: u32) -> bool {
        if self.is_optimizing
            || self.stopped
            || !self.settings.auto_cleanup_enabled
            || self.settings.auto_cleanup_threshold == 0
            || load < self.settings.auto_cleanup_threshold
            || self.settings.memory_areas().is_empty()
        {
            self.reset_threshold();
            return false;
        }
        if let Some(previous) = self.last_threshold_sample {
            let elapsed = now.saturating_duration_since(previous);
            if elapsed < AUTO_CLEANUP_POLL_INTERVAL {
                return false;
            }
            if elapsed >= AUTO_CLEANUP_POLL_INTERVAL * 2 {
                self.above_threshold_ticks = 0;
            }
        }
        self.last_threshold_sample = Some(now);
        self.above_threshold_ticks = self.above_threshold_ticks.saturating_add(1);
        let due = threshold_trigger_due(
            self.above_threshold_ticks,
            self.cleanup_timing
                .allows(Some(AutoCleanupSource::Threshold), now),
        );
        if due {
            self.above_threshold_ticks = 0;
        }
        due
    }
}

fn sections_from_status(
    physical: Option<MemoryStatus>,
    commit: Option<CommitStatus>,
) -> (MemorySection, MemorySection) {
    let physical = match physical {
        Some(status) => MemorySection {
            title: t!("memory.physical").into_owned(),
            total: status.total_phys,
            used: status.used_phys(),
            avail: status.avail_phys,
            used_percent: status.memory_load as f32,
        },
        None => MemorySection::unavailable(&t!("memory.physical")),
    };
    let virtual_mem = match commit {
        Some(status) if status.limit > 0 => MemorySection {
            title: t!("memory.virtual").into_owned(),
            total: status.limit,
            used: status.used,
            avail: status.limit.saturating_sub(status.used),
            used_percent: (status.used as f64 / status.limit as f64 * 100.0).round() as f32,
        },
        _ => MemorySection::unavailable(&t!("memory.virtual")),
    };
    (physical, virtual_mem)
}

fn open_config_dir() {
    let dir = Settings::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.to_string_lossy().into_owned();
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

fn cleanup_finished(source: Option<AutoCleanupSource>, completed: usize) -> TrayCommand {
    // 部分成功也要冷却，避免在短时间内重做已经成功的清理步骤。
    TrayCommand::OptimizeFinished {
        source,
        succeeded: completed > 0,
        at: Instant::now(),
    }
}

fn check_worker_start(
    busy: &mut bool,
    result: std::io::Result<()>,
    stop_spin: impl FnOnce(),
) -> std::io::Result<()> {
    result.inspect_err(|_| {
        *busy = false;
        stop_spin();
    })
}

fn cleanup_start_toast() -> (Cow<'static, str>, Cow<'static, str>) {
    locale::with_current(|| {
        (
            t!("notification.optimize_start_title"),
            t!("notification.optimize_start_body"),
        )
    })
}

fn show_notification(title: &str, body: &str) {
    if let Err(error) = win32::notification::show(title, body) {
        crate::log_msg(&format!("[notification] {error:#}"));
    }
}

fn spawn_metrics_loop(command_tx: CommandTx) -> std::io::Result<()> {
    thread::Builder::new()
        .name("metrics".into())
        .spawn(move || {
            // Only this thread samples counters. Hover and cleanup reuse the latest reading.
            let mut sampler = SystemMetricsSampler::new();
            sampler.refresh();
            thread::sleep(Duration::from_millis(200));
            loop {
                sampler.refresh();
                if command_tx
                    .send(TrayCommand::Metrics(sampler.snapshot()))
                    .is_err()
                {
                    break;
                }
                thread::sleep(METRICS_INTERVAL);
            }
        })
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::settings::tests::with_temp_appdata;

    #[test]
    fn hover_does_not_advance_threshold_in_fallback_mode() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(
            Settings {
                auto_cleanup_enabled: true,
                auto_cleanup_threshold: 100,
                ..Settings::default()
            },
            tx,
        );
        app.configure_metrics(Err(std::io::Error::other("no worker")));
        // A stale high must survive hover, but not the next tick, whatever the actual load.
        let previous = Instant::now() - AUTO_CLEANUP_POLL_INTERVAL * 2;
        assert!(!app.sample_threshold(previous, 100));
        app.dispatch(TrayCommand::RefreshTooltip);
        assert_eq!(app.last_threshold_sample, Some(previous));
        app.dispatch(TrayCommand::FallbackSample);
        assert_ne!(app.last_threshold_sample, Some(previous));
    }

    #[test]
    fn threshold_sampling_needs_two_spaced_readings_even_after_hover_or_resume() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(
            Settings {
                auto_cleanup_enabled: true,
                auto_cleanup_threshold: 80,
                ..Settings::default()
            },
            tx,
        );
        let now = Instant::now();
        assert!(!app.sample_threshold(now, 90));
        assert!(!app.sample_threshold(now + Duration::from_secs(1), 90));
        assert!(app.sample_threshold(now + Duration::from_secs(5), 90));
        assert!(!app.sample_threshold(now + Duration::from_secs(6), 90));
        assert!(!app.sample_threshold(now + Duration::from_secs(10), 90));
        assert!(!app.sample_threshold(now + Duration::from_secs(60), 90));
        app.settings.auto_cleanup_threshold = 0;
        assert!(!app.sample_threshold(now + Duration::from_secs(65), 90));
        app.settings.auto_cleanup_threshold = 80;
        assert!(!app.sample_threshold(now + Duration::from_secs(66), 90));
        assert!(app.sample_threshold(now + Duration::from_secs(71), 90));
    }

    #[test]
    fn brief_dip_restarts_the_full_threshold_interval() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(
            Settings {
                auto_cleanup_threshold: 80,
                ..Settings::default()
            },
            tx,
        );
        let now = Instant::now();
        assert!(!app.sample_threshold(now, 80));
        assert!(!app.sample_threshold(now + Duration::from_secs(2), 79));
        assert!(!app.sample_threshold(now + Duration::from_secs(3), 80));
        assert!(!app.sample_threshold(now + Duration::from_secs(5), 90));
        assert!(app.sample_threshold(now + Duration::from_secs(8), 80));
    }

    #[test]
    fn start_notification_keeps_its_language_after_a_switch() {
        locale::with_locale("zh-TW", || {
            let (title, body) = cleanup_start_toast();
            rust_i18n::set_locale("en");
            assert!(title.contains("記憶體") && body.contains("記憶體"));
            let (title, body) = cleanup_start_toast();
            assert!(title.contains("Memory") && body.contains("memory"));
        });
    }

    #[test]
    fn tray_toggles_only_the_selected_area_and_its_conflict() {
        with_temp_appdata(|_| {
            let (tx, _rx) = tray::command_channel().unwrap();
            let mut app = Runtime::new(
                Settings {
                    memory_areas: 1,
                    ..Settings::default()
                },
                tx,
            );
            let disk = Settings {
                memory_areas: 3,
                ..Settings::default()
            };
            disk.try_save().unwrap();
            app.handle_menu_action("area_working_set");
            assert_eq!(
                Settings::load().memory_areas(),
                MemoryAreas::SYSTEM_FILE_CACHE
            );
            app.handle_menu_action("area_standby_list_low");
            app.handle_menu_action("area_standby_list");
            assert_eq!(
                Settings::load().memory_areas(),
                MemoryAreas::SYSTEM_FILE_CACHE | MemoryAreas::STANDBY_LIST
            );
        });
    }

    #[test]
    fn monitor_rearms_only_when_an_area_becomes_available() {
        with_temp_appdata(|_| {
            let (tx, _rx) = tray::command_channel().unwrap();
            let mut app = Runtime::new(
                Settings {
                    memory_areas: 0,
                    auto_cleanup_enabled: true,
                    ..Settings::default()
                },
                tx,
            );
            app.sync_low_memory_monitor(Instant::now());
            assert!(app.low_memory_monitor.is_none());
            app.handle_menu_action("area_working_set");
            let id = app.low_memory_monitor.as_ref().unwrap().worker_id();
            app.handle_menu_action("area_system_file_cache");
            assert_eq!(app.low_memory_monitor.as_ref().unwrap().worker_id(), id);
            app.handle_menu_action("area_working_set");
            app.handle_menu_action("area_system_file_cache");
            assert!(app.low_memory_monitor.is_none());
        });
    }

    #[test]
    fn tray_edits_and_shutdown_preserve_external_settings() {
        with_temp_appdata(|_| {
            let (tx, _rx) = tray::command_channel().unwrap();
            let mut app = Runtime::new(Settings::load(), tx);
            let path = Settings::config_dir().join("settings.toml");
            std::fs::write(
                &path,
                "cleanup_hotkey = 'Ctrl+Shift+X'\ntaskbar_font_point_size = 17\n",
            )
            .unwrap();
            app.handle_menu_action("notifications");
            let saved = Settings::load();
            assert_eq!(saved.cleanup_hotkey, "Ctrl+Shift+X");
            assert_eq!(saved.taskbar_font_point_size, 17);
            assert!(!saved.show_optimization_notifications);

            let edited = "# handmade\nlanguage = 'en'\n";
            std::fs::write(&path, edited).unwrap();
            app.shutdown();
            assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
        });
    }

    #[test]
    fn changing_threshold_requires_two_fresh_samples_without_rearming_low_memory() {
        with_temp_appdata(|_| {
            let (tx, _rx) = tray::command_channel().unwrap();
            let mut app = Runtime::new(Settings::default(), tx);
            app.set_threshold(70);
            let monitor = app.low_memory_monitor.as_ref().unwrap().worker_id();
            let now = Instant::now();
            assert!(!app.sample_threshold(now, 75));
            app.set_threshold(90);
            assert!(!app.sample_threshold(now + AUTO_CLEANUP_POLL_INTERVAL, 91));
            assert!(app.sample_threshold(now + AUTO_CLEANUP_POLL_INTERVAL * 2, 90));
            app.set_threshold(0);
            assert_eq!(
                app.low_memory_monitor.as_ref().unwrap().worker_id(),
                monitor
            );
            app.handle_menu_action("auto_cleanup");
            assert!(app.low_memory_monitor.is_none());
            app.set_threshold(90);
            assert!(app.low_memory_monitor.is_some());
            assert!(!app.sample_threshold(now + AUTO_CLEANUP_POLL_INTERVAL * 3, 95));
        });
    }

    #[test]
    fn missing_commit_reading_does_not_interrupt_physical_pressure() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(
            Settings {
                auto_cleanup_threshold: 80,
                ..Default::default()
            },
            tx,
        );
        let status = MemoryStatus {
            total_phys: 1000,
            avail_phys: 100,
            memory_load: 90,
        };
        let now = Instant::now();
        let (physical, commit) = sections_from_status(Some(status), None);
        assert_eq!(commit.percent_label(), "—");
        assert_eq!(physical.percent_label(), "90%");
        assert!(!app.sample_threshold(now, physical.used_percent as u32));
        assert!(app.sample_threshold(
            now + AUTO_CLEANUP_POLL_INTERVAL,
            physical.used_percent as u32
        ));
        let (physical, commit) = sections_from_status(
            None,
            Some(CommitStatus {
                limit: 400,
                used: 300,
            }),
        );
        assert_eq!(physical.percent_label(), "—");
        assert_eq!(commit.percent_label(), "75%");
    }

    #[test]
    fn deferred_low_memory_survives_the_middle_band_until_pressure_returns() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let (monitor, signal) =
            win32::memory_notification::MemoryNotificationMonitor::with_pressure_event(tx.clone());
        let worker = monitor.worker_id().unwrap();
        let mut app = Runtime::new(Settings::default(), tx);
        app.low_memory_monitor = Some(monitor);
        let source = Some(AutoCleanupSource::LowMemoryNotification);
        let now = Instant::now();
        signal(true);
        app.is_optimizing = true;
        app.handle_command(TrayCommand::MemoryPressure {
            worker,
            low_since: Some(now),
        });
        signal(false);
        app.is_optimizing = false;
        app.run_optimize(source);
        assert!(!app.can_optimize(source, now));
        signal(true);
        assert!(app.can_optimize(source, now));
        app.record_cleanup_result(source, true, now);
        assert!(!app.can_optimize(source, now));
    }

    #[test]
    fn late_completion_preserves_new_pressure_and_recovery_ends_it() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(Settings::default(), tx);
        let at = Instant::now();
        app.sync_low_memory_monitor(at);
        let worker = app
            .low_memory_monitor
            .as_ref()
            .unwrap()
            .worker_id()
            .unwrap();
        let newer = at + Duration::from_millis(1);
        app.is_optimizing = true;
        app.handle_command(TrayCommand::MemoryPressure {
            worker,
            low_since: Some(newer),
        });
        app.handle_command(TrayCommand::OptimizeFinished {
            source: None,
            succeeded: true,
            at,
        });
        assert_eq!(app.low_memory_pending, Some(newer));
        app.handle_command(TrayCommand::MemoryPressure {
            worker,
            low_since: None,
        });
        app.record_cleanup_result(Some(AutoCleanupSource::LowMemoryNotification), false, newer);
        assert!(app.low_memory_pending.is_none());
    }

    #[test]
    fn automatic_failures_use_short_backoff_instead_of_success_cooldown() {
        for (source, completed, due, due_after_retry) in [
            (Some(AutoCleanupSource::Threshold), 0, false, true),
            (
                Some(AutoCleanupSource::LowMemoryNotification),
                0,
                false,
                true,
            ),
            (None, 1, true, true),
            (Some(AutoCleanupSource::Threshold), 1, false, false),
            (
                Some(AutoCleanupSource::LowMemoryNotification),
                1,
                false,
                false,
            ),
        ] {
            let (tx, _rx) = tray::command_channel().unwrap();
            let settings = Settings {
                auto_cleanup_threshold: 80,
                ..Default::default()
            };
            let mut app = Runtime::new(settings, tx);
            if source == Some(AutoCleanupSource::LowMemoryNotification) {
                app.low_memory_pending = Some(Instant::now());
            }
            app.handle_command(cleanup_finished(source, completed));
            let now = Instant::now();
            assert!(!app.sample_threshold(now, 90));
            assert_eq!(
                app.sample_threshold(now + AUTO_CLEANUP_POLL_INTERVAL, 90),
                due,
                "{source:?}, {completed} completed"
            );
            assert_eq!(
                app.cleanup_timing.allows(
                    Some(AutoCleanupSource::Threshold),
                    Instant::now() + Duration::from_secs(30)
                ),
                due_after_retry
            );
            assert_eq!(
                app.low_memory_pending.is_some(),
                source == Some(AutoCleanupSource::LowMemoryNotification) && completed == 0
            );
        }
    }

    #[test]
    fn stopped_monitor_recovers_at_most_once_per_retry_interval() {
        let (tx, _rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(Settings::default(), tx);
        let now = Instant::now();
        app.sync_low_memory_monitor(now);
        let monitor = app.low_memory_monitor.as_mut().unwrap();
        let first = monitor.worker_id();
        monitor.stop();
        app.sync_low_memory_monitor(now + Duration::from_secs(29));
        assert!(app.low_memory_monitor.as_ref().unwrap().is_finished());
        app.sync_low_memory_monitor(now + Duration::from_secs(30));
        let recovered = app.low_memory_monitor.as_ref().unwrap();
        assert_ne!(recovered.worker_id(), first);
        assert!(!recovered.is_finished());
        app.shutdown();
        app.sync_low_memory_monitor(now + Duration::from_secs(90));
        assert!(app.low_memory_monitor.is_none());
    }

    #[test]
    fn failed_metrics_worker_keeps_sampling_in_an_idle_message_loop() {
        let (tx, rx) = tray::command_channel().unwrap();
        let mut app = Runtime::new(Settings::default(), tx.clone());
        let interval = app.configure_metrics(Err(std::io::Error::other("no threads")));
        app.refresh_stats();
        let (samples, readings) = std::sync::mpsc::channel();
        let pump = thread::spawn(move || {
            tray::run_loop(rx, interval, |command| {
                if let TrayCommand::FallbackSample = command {
                    app.dispatch(command);
                    let connected = app.metrics_sampler.as_ref().unwrap().has_active_network();
                    samples
                        .send((app.physical.total, app.cpu_network, connected))
                        .unwrap();
                }
            });
        });
        let first = readings.recv_timeout(Duration::from_secs(4));
        let second = readings.recv_timeout(Duration::from_secs(4));
        tx.send(TrayCommand::Quit).unwrap();
        pump.join().unwrap();
        for reading in [first, second] {
            let (total, metrics, connected) = reading.expect("periodic sample without user input");
            assert!(total > 0 && metrics.cpu_percent.is_some_and(f32::is_finite));
            assert_eq!(metrics.download_bps.is_some(), connected);
            assert_eq!(metrics.upload_bps.is_some(), connected);
        }
    }

    #[test]
    fn failed_worker_start_resets_busy_state_and_allows_retry() {
        let mut busy = true;
        let mut stopped = false;
        assert!(
            check_worker_start(&mut busy, Err(std::io::Error::other("no threads")), || {
                stopped = true
            })
            .is_err()
        );
        assert!(!busy && stopped);
        busy = true;
        assert!(check_worker_start(&mut busy, Ok(()), || panic!("early stop")).is_ok());
        assert!(busy);
    }
}
