//! 可配置内存占用阈值的自动清理触发策略。
//! 系统低内存通知见 `win32::memory_notification`。

use std::time::{Duration, Instant};

use crate::settings::{CleanupHistoryEntry, CleanupHistorySource, Settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoCleanupStatus {
    Disabled,
    NoAreas,
    MonitorFailed,
    ThresholdOnly,
    Monitoring,
}

impl AutoCleanupStatus {
    pub(crate) fn from_settings(settings: &Settings, listening: bool) -> Self {
        if !settings.auto_cleanup_enabled {
            Self::Disabled
        } else if settings.memory_areas().is_empty() {
            Self::NoAreas
        } else if listening {
            Self::Monitoring
        } else if settings.auto_cleanup_threshold > 0 {
            Self::ThresholdOnly
        } else {
            Self::MonitorFailed
        }
    }

    pub(crate) fn can_retry(self) -> bool {
        matches!(self, Self::MonitorFailed | Self::ThresholdOnly)
    }
}

/// 计入持续高占用的两次读数至少相隔五秒。
pub const AUTO_CLEANUP_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// 连续高于阈值多少次轮询后才触发阈值清理，
/// 避免瞬时尖峰误触发。
pub const AUTO_CLEANUP_SUSTAINED_TICKS: u32 = 2;
/// 阈值触发的自动清理之间的最短间隔。
pub const AUTO_CLEANUP_THRESHOLD_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// 自动清理的请求来源；写入调试日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCleanupSource {
    LowMemoryNotification,
    Threshold,
}

impl AutoCleanupSource {
    pub fn log_label(self) -> &'static str {
        match self {
            Self::LowMemoryNotification => "Windows low-memory notification",
            Self::Threshold => "memory usage threshold",
        }
    }
}

impl From<AutoCleanupSource> for crate::settings::CleanupHistorySource {
    fn from(value: AutoCleanupSource) -> Self {
        match value {
            AutoCleanupSource::LowMemoryNotification => Self::LowMemoryNotification,
            AutoCleanupSource::Threshold => Self::Threshold,
        }
    }
}

const MIN_AVAILABLE_GAIN: u64 = 64 * 1024 * 1024;

const RETRY_SECONDS: [u64; 5] = [30, 60, 120, 300, 600];

/// 低收益冷却只影响阈值；完全失败的重试间隔适用于两种自动触发。
#[derive(Default)]
pub(crate) struct ThresholdSchedule {
    last_automatic: Option<Instant>,
    low_yield_streak: u8,
    retry_at: Option<Instant>,
    retry_step: usize,
    last_high: Option<Instant>,
    above_threshold_ticks: u32,
}

impl ThresholdSchedule {
    pub(crate) fn record(&mut self, started: Instant, result: &CleanupHistoryEntry) {
        self.reset_samples();
        if result.completed_count > 0 {
            self.retry_at = None;
            self.retry_step = 0;
        }
        if result.source == CleanupHistorySource::Manual {
            return;
        }
        if result.completed_count == 0 {
            let finished = started + Duration::from_millis(result.duration_millis);
            self.retry_at = Some(finished + Duration::from_secs(RETRY_SECONDS[self.retry_step]));
            self.retry_step = (self.retry_step + 1).min(RETRY_SECONDS.len() - 1);
            return;
        }
        self.last_automatic = Some(started);
        if result.memory_sample_available {
            let gain = result
                .available_after
                .saturating_sub(result.available_before);
            if result.memory_load_after < result.memory_load_before || gain >= MIN_AVAILABLE_GAIN {
                self.low_yield_streak = 0;
            } else {
                self.low_yield_streak = self.low_yield_streak.saturating_add(1);
            }
        }
    }

    pub(crate) fn retry_delay(&self, now: Instant) -> Duration {
        self.retry_at
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }

    pub(crate) fn reset_samples(&mut self) {
        self.above_threshold_ticks = 0;
        self.last_high = None;
    }

    pub(crate) fn sample(&mut self, now: Instant, load: Option<u32>, threshold: u32) -> bool {
        if threshold == 0 || load.is_none_or(|load| load < threshold) {
            self.reset_samples();
            return false;
        }
        if let Some(last) = self.last_high {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < AUTO_CLEANUP_POLL_INTERVAL {
                return false;
            }
            if elapsed >= AUTO_CLEANUP_POLL_INTERVAL * 2 {
                self.reset_samples();
            }
        }
        self.last_high = Some(now);
        self.above_threshold_ticks = self.above_threshold_ticks.saturating_add(1);
        let due = threshold_trigger_due(self.above_threshold_ticks, self.remaining(now).is_zero());
        if due {
            self.reset_samples();
        }
        due
    }

    pub(crate) fn cooldown(&self) -> Duration {
        let multiplier = match self.low_yield_streak {
            0 | 1 => 1,
            2 => 2,
            3 => 4,
            _ => 6,
        };
        AUTO_CLEANUP_THRESHOLD_COOLDOWN * multiplier
    }

    pub(crate) fn remaining(&self, now: Instant) -> Duration {
        self.last_automatic
            .map_or(Duration::ZERO, |last| {
                self.cooldown()
                    .saturating_sub(now.saturating_duration_since(last))
            })
            .max(self.retry_delay(now))
    }

    /// 冷却临近结束时再开始采样，避免隐藏到托盘后空转。
    pub(crate) fn until_sampling(&self, now: Instant) -> Duration {
        let sample_window = AUTO_CLEANUP_POLL_INTERVAL * (AUTO_CLEANUP_SUSTAINED_TICKS - 1);
        self.remaining(now).saturating_sub(sample_window)
    }
}

/// 本轮轮询是否应触发阈值清理。
pub fn threshold_trigger_due(above_threshold_ticks: u32, cooldown_elapsed: bool) -> bool {
    above_threshold_ticks >= AUTO_CLEANUP_SUSTAINED_TICKS && cooldown_elapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_failure_preserves_threshold_trigger_and_recovers_on_retry() {
        let mut settings = Settings {
            auto_cleanup_enabled: true,
            ..Settings::default()
        };
        assert_eq!(
            AutoCleanupStatus::from_settings(&settings, false),
            AutoCleanupStatus::MonitorFailed
        );
        settings.auto_cleanup_threshold = 90;
        assert_eq!(
            AutoCleanupStatus::from_settings(&settings, false),
            AutoCleanupStatus::ThresholdOnly
        );
        assert_eq!(
            AutoCleanupStatus::from_settings(&settings, true),
            AutoCleanupStatus::Monitoring
        );
    }

    #[test]
    fn no_areas_pauses_enabled_cleanup_without_offering_monitor_retry() {
        let mut settings = Settings {
            auto_cleanup_enabled: true,
            memory_areas: 0,
            auto_cleanup_threshold: 80,
            ..Settings::default()
        };
        let status = AutoCleanupStatus::from_settings(&settings, false);
        assert_eq!(status, AutoCleanupStatus::NoAreas);
        assert!(!status.can_retry());
        settings.auto_cleanup_enabled = false;
        assert_eq!(
            AutoCleanupStatus::from_settings(&settings, false),
            AutoCleanupStatus::Disabled
        );
    }

    #[test]
    fn threshold_trigger_requires_sustained_pressure() {
        let cooldown_elapsed = true;
        assert!(!threshold_trigger_due(0, cooldown_elapsed));
        assert!(!threshold_trigger_due(
            AUTO_CLEANUP_SUSTAINED_TICKS - 1,
            cooldown_elapsed
        ));
        assert!(threshold_trigger_due(
            AUTO_CLEANUP_SUSTAINED_TICKS,
            cooldown_elapsed
        ));
    }

    #[test]
    fn threshold_trigger_requires_cooldown_elapsed() {
        assert!(!threshold_trigger_due(AUTO_CLEANUP_SUSTAINED_TICKS, false));
        assert!(threshold_trigger_due(
            AUTO_CLEANUP_SUSTAINED_TICKS + 5,
            true
        ));
    }

    fn low_yield_result() -> CleanupHistoryEntry {
        CleanupHistoryEntry::new(
            CleanupHistorySource::Threshold,
            1,
            1,
            0,
            100,
            90,
            90,
            100,
            80,
        )
    }

    #[test]
    fn repeated_low_yield_extends_cooldown_but_caps_at_one_hour() {
        let mut schedule = ThresholdSchedule::default();
        let mut now = Instant::now();
        let result = low_yield_result();
        for minutes in [10, 20, 40, 60, 60] {
            schedule.record(now, &result);
            let end = now + Duration::from_secs(minutes * 60);
            assert_eq!(
                schedule.remaining(end - Duration::from_secs(1)),
                Duration::from_secs(1)
            );
            assert!(schedule.remaining(end).is_zero());
            now = end;
        }
    }

    #[test]
    fn either_pressure_drop_or_available_gain_resets_backoff() {
        let mut result = low_yield_result();
        result.available_after = result.available_before + MIN_AVAILABLE_GAIN - 1;
        let mut schedule = ThresholdSchedule::default();
        let now = Instant::now();
        for pressure_drop in [false, true] {
            schedule.record(now, &result);
            schedule.record(now, &result);
            assert!(schedule.cooldown() > AUTO_CLEANUP_THRESHOLD_COOLDOWN);
            let mut improved = result.clone();
            if pressure_drop {
                improved.memory_load_after -= 1;
            } else {
                improved.available_after += 1;
            }
            schedule.record(now, &improved);
            assert_eq!(schedule.cooldown(), AUTO_CLEANUP_THRESHOLD_COOLDOWN);
        }
    }

    #[test]
    fn manual_cleanup_and_missing_samples_do_not_change_backoff() {
        let now = Instant::now();
        let mut schedule = ThresholdSchedule::default();
        let mut result = low_yield_result();
        schedule.record(now, &result);
        schedule.record(now, &result);
        let later = now + Duration::from_secs(60);
        result.source = CleanupHistorySource::Manual;
        result.memory_load_after = 40;
        schedule.record(later, &result);
        assert_eq!(schedule.remaining(later), Duration::from_secs(19 * 60));
        result.source = CleanupHistorySource::LowMemoryNotification;
        result.memory_sample_available = false;
        schedule.record(later, &result);
        assert_eq!(schedule.remaining(later), Duration::from_secs(20 * 60));
    }

    #[test]
    fn backoff_still_samples_twice_in_time_for_the_deadline() {
        let mut schedule = ThresholdSchedule::default();
        let start = Instant::now();
        assert!(schedule.remaining(start).is_zero());
        assert!(schedule.until_sampling(start).is_zero());
        schedule.record(start, &low_yield_result());
        schedule.record(start, &low_yield_result());
        let first = start + schedule.until_sampling(start);
        assert!(!schedule.sample(first, Some(90), 80));
        assert!(schedule.sample(start + schedule.cooldown(), Some(90), 80));
    }

    #[test]
    fn brief_dip_and_suspend_restart_the_pressure_window() {
        let mut schedule = ThresholdSchedule::default();
        let start = Instant::now();
        let mut sample =
            |second, load| schedule.sample(start + Duration::from_secs(second), load, 80);
        assert!(!sample(0, Some(90)));
        assert!(!sample(2, Some(79)));
        assert!(!sample(3, Some(80)));
        assert!(!sample(5, Some(80)));
        assert!(sample(8, Some(80)));
        assert!(!sample(10, Some(95)));
        assert!(!sample(20, Some(95)));
        assert!(!sample(23, None));
        assert!(!sample(25, Some(90)));
        assert!(sample(30, Some(90)));
    }

    #[test]
    fn failed_automatic_cleanup_backs_off_from_completion_until_any_success() {
        let mut schedule = ThresholdSchedule::default();
        let mut result = low_yield_result();
        result.completed_count = 0;
        result.failed_count = 1;
        result.duration_millis = 2000;
        let mut now = Instant::now();
        for delay in [30, 60, 120, 300, 600, 600] {
            schedule.record(now, &result);
            now += Duration::from_secs(2);
            assert_eq!(schedule.remaining(now), Duration::from_secs(delay));
            assert_eq!(schedule.retry_delay(now), Duration::from_secs(delay));
            result.source = CleanupHistorySource::LowMemoryNotification;
            now += Duration::from_secs(delay);
        }
        schedule.record(now, &result);
        result.completed_count = 1;
        result.source = CleanupHistorySource::Manual;
        schedule.record(now, &result);
        assert!(schedule.remaining(now).is_zero());
    }
}
