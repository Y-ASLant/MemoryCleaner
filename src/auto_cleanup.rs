//! 可配置内存占用阈值的自动清理触发策略。
//! 系统低内存通知见 `win32::memory_notification`。

use std::time::{Duration, Instant};

/// 自动清理监视器重新评估触发条件的间隔。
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

const RETRY_SECONDS: [u64; 5] = [30, 60, 120, 300, 600];

/// 成功冷却只约束阈值；失败退避同时约束两种自动触发，不阻止手动清理。
#[derive(Default)]
pub(crate) struct CleanupTiming {
    last_auto_success: Option<Instant>,
    retry_at: Option<Instant>,
    retry_step: usize,
}

impl CleanupTiming {
    pub(crate) fn allows(&self, source: Option<AutoCleanupSource>, now: Instant) -> bool {
        let Some(source) = source else {
            return true;
        };
        self.retry_at.is_none_or(|at| now >= at)
            && (source != AutoCleanupSource::Threshold
                || threshold_cooldown_elapsed(
                    self.last_auto_success
                        .map(|at| now.saturating_duration_since(at)),
                ))
    }

    pub(crate) fn record(
        &mut self,
        source: Option<AutoCleanupSource>,
        succeeded: bool,
        at: Instant,
    ) {
        if succeeded {
            self.retry_at = None;
            self.retry_step = 0;
            if source.is_some() {
                self.last_auto_success = Some(at);
            }
        } else if source.is_some() {
            self.retry_at = Some(at + Duration::from_secs(RETRY_SECONDS[self.retry_step]));
            self.retry_step = (self.retry_step + 1).min(RETRY_SECONDS.len() - 1);
        }
    }
}

/// 本轮轮询是否应触发阈值清理。
pub fn threshold_trigger_due(above_threshold_ticks: u32, cooldown_elapsed: bool) -> bool {
    above_threshold_ticks >= AUTO_CLEANUP_SUSTAINED_TICKS && cooldown_elapsed
}

/// 结合最近一次自动清理时间，判断阈值清理是否可执行。
/// 首次清理没有冷却起点。
pub fn threshold_cooldown_elapsed(elapsed_since_cleanup: Option<Duration>) -> bool {
    elapsed_since_cleanup.is_none_or(|elapsed| elapsed >= AUTO_CLEANUP_THRESHOLD_COOLDOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_failures_back_off_both_automatic_sources_but_not_manual_cleanup() {
        let mut timing = CleanupTiming::default();
        let mut now = Instant::now();
        let threshold = Some(AutoCleanupSource::Threshold);
        let low = Some(AutoCleanupSource::LowMemoryNotification);
        for seconds in [30, 60, 120, 300, 600, 600] {
            timing.record(threshold, false, now);
            assert!(timing.allows(None, now));
            now += Duration::from_secs(seconds);
            for source in [threshold, low] {
                assert!(!timing.allows(source, now - Duration::from_millis(1)));
                assert!(timing.allows(source, now));
            }
        }
        timing.record(low, true, now);
        assert!(timing.allows(low, now));
        assert!(!timing.allows(threshold, now));
        timing.record(low, false, now);
        assert!(!timing.allows(low, now + Duration::from_secs(29)));
        assert!(timing.allows(low, now + Duration::from_secs(30)));
        assert!(!timing.allows(threshold, now + Duration::from_secs(599)));
        assert!(timing.allows(threshold, now + Duration::from_secs(600)));
    }

    #[test]
    fn manual_failure_does_not_delay_automatic_cleanup() {
        let mut timing = CleanupTiming::default();
        let now = Instant::now();
        timing.record(None, false, now);
        assert!(timing.allows(Some(AutoCleanupSource::Threshold), now));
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

    #[test]
    fn initial_threshold_trigger_has_no_cooldown() {
        assert!(threshold_cooldown_elapsed(None));
        assert!(!threshold_cooldown_elapsed(Some(Duration::from_secs(
            9 * 60 + 59
        ))));
        assert!(threshold_cooldown_elapsed(Some(
            AUTO_CLEANUP_THRESHOLD_COOLDOWN
        )));
    }
}
