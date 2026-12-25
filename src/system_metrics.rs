//! CPU 与网速采样（`sysinfo`）。
//!
//! CPU 占用与网速都依赖两次采样差分；初始化及恢复时先建立基线。

use std::ffi::OsStr;
use std::time::Duration;

use rust_i18n::t;
use sysinfo::{CpuRefreshKind, InterfaceOperationalState, Networks, RefreshKind, System};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;

const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const MAX_SAMPLE_GAP: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq)]
struct SampleTime {
    uptime: Duration,
    awake: Duration,
}

impl SampleTime {
    fn now() -> Self {
        // Windows 8 上也可用；两个时钟都不受系统时间校准影响。
        let uptime = Duration::from_millis(unsafe { GetTickCount64() });
        let mut ticks = 0;
        let awake = if unsafe { QueryUnbiasedInterruptTime(&mut ticks) }.as_bool() {
            Duration::from_nanos(ticks * 100)
        } else {
            uptime
        };
        Self { uptime, awake }
    }
}

struct Source<T> {
    counters: Option<T>,
    retry_at: Duration,
}

impl<T> Source<T> {
    fn new(counters: Option<T>, now: Duration) -> Self {
        Self {
            counters,
            retry_at: now + RETRY_INTERVAL,
        }
    }

    fn sample<R>(
        &mut self,
        now: Duration,
        reset: bool,
        init: impl FnOnce() -> Option<T>,
        read: impl FnOnce(&mut T) -> Option<R>,
    ) -> Option<R> {
        if let Some(counters) = self.counters.as_mut() {
            if !reset {
                return read(counters);
            }
        } else if now < self.retry_at {
            return None;
        }

        // 新计数器只建立基线，不能用前一个采样周期计算差分。
        *self = Self::new(init(), now);
        None
    }
}

fn init_cpu() -> Option<System> {
    System::new_with_specifics(
        RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing().with_usage()),
    )
    .ok()
}

fn init_networks() -> Option<Networks> {
    Networks::new_with_refreshed_list().ok()
}

/// 一次展示用快照。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuNetworkSnapshot {
    /// 0..=100；尚无有效差分时为 `None`。
    pub cpu_percent: Option<f32>,
    /// 下行字节/秒；尚无有效差分时为 `None`。
    pub download_bps: Option<f64>,
    /// 上行字节/秒；尚无有效差分时为 `None`。
    pub upload_bps: Option<f64>,
}

impl CpuNetworkSnapshot {
    pub const fn unavailable() -> Self {
        Self {
            cpu_percent: None,
            download_bps: None,
            upload_bps: None,
        }
    }

    pub fn cpu_label(&self) -> String {
        match self.cpu_percent {
            Some(percent) => format!("{}%", percent.round().clamp(0.0, 100.0) as u32),
            None => "—".into(),
        }
    }

    pub fn download_label(&self) -> String {
        match self.download_bps {
            Some(bps) => format_rate(bps),
            None => "—".into(),
        }
    }

    pub fn upload_label(&self) -> String {
        match self.upload_bps {
            Some(bps) => format_rate(bps),
            None => "—".into(),
        }
    }

    pub fn summary_line(&self) -> String {
        t!(
            "metrics.cpu_network_summary",
            cpu = self.cpu_label(),
            down = self.download_label(),
            up = self.upload_label()
        )
        .to_string()
    }
}

/// 持有 `sysinfo` 状态，供周期性刷新。
pub struct SystemMetricsSampler {
    system: Source<System>,
    networks: Source<Networks>,
    last_at: SampleTime,
    snapshot: CpuNetworkSnapshot,
}

impl SystemMetricsSampler {
    pub fn new() -> Self {
        let system = init_cpu();
        let networks = init_networks();
        let last_at = SampleTime::now();
        Self {
            system: Source::new(system, last_at.uptime),
            networks: Source::new(networks, last_at.uptime),
            last_at,
            snapshot: CpuNetworkSnapshot::unavailable(),
        }
    }

    pub fn snapshot(&self) -> CpuNetworkSnapshot {
        self.snapshot
    }

    #[cfg(test)]
    pub(crate) fn has_active_network(&self) -> bool {
        self.networks.counters.as_ref().is_some_and(|networks| {
            networks
                .iter()
                .any(|(name, data)| include_interface(name, data.operational_state()))
        })
    }

    /// 刷新 CPU/网速。有展示变化时返回 `true`。
    pub fn refresh(&mut self) -> bool {
        self.refresh_at(SampleTime::now())
    }

    fn refresh_at(&mut self, now: SampleTime) -> bool {
        let elapsed = now.uptime.saturating_sub(self.last_at.uptime);
        let awake = now.awake.saturating_sub(self.last_at.awake);
        // 仅 uptime 包含睡眠时间。允许两次读钟之间的调度误差。
        let reset = elapsed >= MAX_SAMPLE_GAP
            || elapsed.saturating_sub(awake) >= Duration::from_millis(100);
        if !reset && elapsed < Duration::from_millis(150) {
            return false;
        }

        self.last_at = now;
        let previous = self.snapshot;
        let cpu_percent = self.system.sample(now.uptime, reset, init_cpu, |system| {
            system.refresh_cpu_usage();
            let usage = system.global_cpu_usage();
            (!system.cpus().is_empty() && usage.is_finite()).then_some(usage)
        });
        let rates = self
            .networks
            .sample(now.uptime, reset, init_networks, |networks| {
                networks.refresh(true);
                let (download, upload) = networks
                    .iter()
                    .filter(|(name, data)| include_interface(name, data.operational_state()))
                    .map(|(_, data)| (data.received(), data.transmitted()))
                    .reduce(|(down, up), (rx, tx)| {
                        (down.saturating_add(rx), up.saturating_add(tx))
                    })?;
                let seconds = elapsed.as_secs_f64();
                Some((download as f64 / seconds, upload as f64 / seconds))
            });
        self.snapshot = CpuNetworkSnapshot {
            cpu_percent,
            download_bps: rates.map(|(down, _)| down),
            upload_bps: rates.map(|(_, up)| up),
        };

        snapshot_changed(previous, self.snapshot)
    }
}

impl Default for SystemMetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

fn include_interface(name: &OsStr, state: InterfaceOperationalState) -> bool {
    if !matches!(
        state,
        InterfaceOperationalState::Up | InterfaceOperationalState::Unknown
    ) {
        return false;
    }
    let lower = name.to_string_lossy().to_ascii_lowercase();
    // Windows 环回 / 隧道占位接口不计入汇总网速。
    !(lower.contains("loopback")
        || lower.contains("isatap")
        || lower.contains("teredo")
        || lower == "lo")
}

fn snapshot_changed(a: CpuNetworkSnapshot, b: CpuNetworkSnapshot) -> bool {
    !approx_opt_f32(a.cpu_percent, b.cpu_percent)
        || !approx_opt_f64(a.download_bps, b.download_bps)
        || !approx_opt_f64(a.upload_bps, b.upload_bps)
}

fn approx_opt_f32(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() < 0.05,
        _ => false,
    }
}

fn approx_opt_f64(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() < 1.0,
        _ => false,
    }
}

/// 速率格式：B/s · KB/s · MB/s · GB/s。
pub fn format_rate(bps: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bps = bps.max(0.0);
    if bps >= GB {
        format!("{:.2} GB/s", bps / GB)
    } else if bps >= MB {
        format!("{:.2} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.2} KB/s", bps / KB)
    } else {
        format!("{:.0} B/s", bps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::with_locale;

    fn at(seconds: u64) -> SampleTime {
        let uptime = Duration::from_secs(seconds);
        SampleTime {
            uptime,
            awake: uptime,
        }
    }

    #[test]
    fn format_rate_uses_binary_units() {
        assert_eq!(format_rate(512.0), "512 B/s");
        assert_eq!(format_rate(2048.0), "2.00 KB/s");
        assert_eq!(format_rate(3.5 * 1024.0 * 1024.0), "3.50 MB/s");
        assert_eq!(format_rate(1.25 * 1024.0 * 1024.0 * 1024.0), "1.25 GB/s");
    }

    #[test]
    fn snapshot_labels_handle_unavailable() {
        with_locale("zh-CN", || {
            let snap = CpuNetworkSnapshot::unavailable();
            assert_eq!(snap.cpu_label(), "—");
            assert_eq!(snap.download_label(), "—");
            assert_eq!(snap.upload_label(), "—");
            assert!(snap.summary_line().contains("CPU"));
        });
    }

    #[test]
    fn short_refresh_does_not_consume_network_counters() {
        let mut sampler = SystemMetricsSampler::new();
        sampler.last_at = at(0);
        sampler.refresh_at(at(1));
        let before = sampler.snapshot();
        let short = Duration::from_millis(1100);
        assert!(!sampler.refresh_at(SampleTime {
            uptime: short,
            awake: short
        }));
        assert_eq!(sampler.last_at, at(1));
        assert_eq!(sampler.snapshot(), before);
    }

    fn assert_sample(sampler: &SystemMetricsSampler) {
        let snapshot = sampler.snapshot();
        assert!(snapshot.cpu_percent.is_some_and(f32::is_finite));
        let connected = sampler.has_active_network();
        assert_eq!(snapshot.download_bps.is_some(), connected);
        assert_eq!(snapshot.upload_bps.is_some(), connected);
    }

    #[test]
    fn failed_sources_recover_independently_after_thirty_seconds() {
        let mut sampler = SystemMetricsSampler {
            system: Source::new(None, Duration::ZERO),
            networks: Source::new(None, Duration::from_secs(5)),
            last_at: at(5),
            snapshot: CpuNetworkSnapshot::unavailable(),
        };
        for second in [15, 25, 29] {
            sampler.refresh_at(at(second));
            assert_eq!(sampler.snapshot(), CpuNetworkSnapshot::unavailable());
            assert!(sampler.system.counters.is_none());
            assert!(sampler.networks.counters.is_none());
        }
        sampler.refresh_at(at(30));
        assert!(sampler.system.counters.is_some());
        assert_eq!(sampler.snapshot(), CpuNetworkSnapshot::unavailable());
        sampler.refresh_at(at(34));
        assert!(sampler.snapshot().cpu_percent.is_some());
        assert!(sampler.networks.counters.is_none());
        sampler.refresh_at(at(35));
        assert!(sampler.networks.counters.is_some());
        assert!(sampler.snapshot().cpu_percent.is_some());
        assert_eq!(sampler.snapshot().download_bps, None);
        assert_eq!(sampler.snapshot().upload_bps, None);
        sampler.refresh_at(at(36));
        assert_sample(&sampler);
    }

    #[test]
    fn suspend_and_prolonged_gaps_discard_only_the_cross_gap_sample() {
        let mut sampler = SystemMetricsSampler::new();
        sampler.last_at = at(0);
        sampler.refresh_at(at(1));
        assert_sample(&sampler);
        // 睡眠后实际运行仅 10 ms；第二次则是没有睡眠的长时间停采。
        for resume in [
            SampleTime {
                uptime: Duration::from_secs(3),
                awake: Duration::from_millis(1010),
            },
            SampleTime {
                uptime: Duration::from_secs(64),
                awake: Duration::from_millis(62010),
            },
        ] {
            assert!(sampler.refresh_at(resume));
            assert_eq!(sampler.snapshot(), CpuNetworkSnapshot::unavailable());
            assert!(sampler.refresh_at(SampleTime {
                uptime: resume.uptime + Duration::from_secs(1),
                awake: resume.awake + Duration::from_secs(1),
            }));
            assert_sample(&sampler);
        }
    }
}
