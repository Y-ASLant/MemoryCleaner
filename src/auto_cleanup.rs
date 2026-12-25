//! 可配置内存占用阈值的自动清理触发策略。
//! 系统低内存通知见 `win32::memory_notification`。

use std::time::Duration;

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

impl From<AutoCleanupSource> for crate::settings::CleanupHistorySource {
    fn from(value: AutoCleanupSource) -> Self {
        match value {
            AutoCleanupSource::LowMemoryNotification => Self::LowMemoryNotification,
            AutoCleanupSource::Threshold => Self::Threshold,
        }
    }
}

/// 冷却期内只保留到期时判定持续压力所需的最后几次采样。
pub(crate) fn threshold_poll_delay(elapsed_since_cleanup: Option<Duration>) -> Duration {
    let Some(elapsed) = elapsed_since_cleanup else {
        return AUTO_CLEANUP_POLL_INTERVAL;
    };
    let sample_window = AUTO_CLEANUP_POLL_INTERVAL * (AUTO_CLEANUP_SUSTAINED_TICKS - 1);
    AUTO_CLEANUP_THRESHOLD_COOLDOWN
        .saturating_sub(elapsed)
        .saturating_sub(sample_window)
        .max(AUTO_CLEANUP_POLL_INTERVAL)
}

/// 本轮轮询是否应触发阈值清理。
pub fn threshold_trigger_due(above_threshold_ticks: u32, cooldown_elapsed: bool) -> bool {
    above_threshold_ticks >= AUTO_CLEANUP_SUSTAINED_TICKS && cooldown_elapsed
}

/// 结合最近一次自动清理时间，判断阈值清理是否可执行。
///
/// 首次清理没有冷却起点。
pub fn threshold_cooldown_elapsed(elapsed_since_cleanup: Option<Duration>) -> bool {
    elapsed_since_cleanup.is_none_or(|elapsed| elapsed >= AUTO_CLEANUP_THRESHOLD_COOLDOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn cooldown_leaves_time_for_fresh_sustained_samples() {
        let mut elapsed = Duration::ZERO;
        for _ in 0..AUTO_CLEANUP_SUSTAINED_TICKS {
            elapsed += threshold_poll_delay(Some(elapsed));
        }
        assert_eq!(elapsed, AUTO_CLEANUP_THRESHOLD_COOLDOWN);
    }

    #[test]
    fn polling_keeps_normal_spacing_near_and_after_cooldown() {
        let end = AUTO_CLEANUP_THRESHOLD_COOLDOWN;
        for elapsed in [
            None,
            Some(end - Duration::from_secs(1)),
            Some(end),
            Some(end * 2),
        ] {
            assert_eq!(threshold_poll_delay(elapsed), AUTO_CLEANUP_POLL_INTERVAL);
        }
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
