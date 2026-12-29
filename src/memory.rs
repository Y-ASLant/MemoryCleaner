use anyhow::{Context, Result};
use rust_i18n::t;
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

#[derive(Debug, Clone, PartialEq)]
pub struct MemorySection {
    pub title: String,
    pub total: u64,
    pub used: u64,
    pub avail: u64,
    pub used_percent: f32,
}

impl MemorySection {
    pub fn header(&self) -> String {
        format!(
            "{} ({})",
            self.title,
            MemoryStatus::format_bytes(self.total)
        )
    }

    pub fn usage_summary(&self) -> String {
        if self.total == 0 {
            return "—".into();
        }
        t!(
            "memory.used_avail",
            used = MemoryStatus::format_bytes(self.used),
            avail = MemoryStatus::format_bytes(self.avail),
        )
        .to_string()
    }

    pub fn unavailable(title: &str) -> Self {
        Self {
            title: title.into(),
            total: 0,
            used: 0,
            avail: 0,
            used_percent: 0.0,
        }
    }

    pub fn is_unavailable(&self) -> bool {
        self.total == 0
    }

    pub fn percent_label(&self) -> String {
        if self.is_unavailable() {
            "—".into()
        } else {
            format!("{}%", self.used_percent.round() as u32)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemWorkingSet {
    pub current: u64,
    pub peak: u64,
}

impl SystemWorkingSet {
    pub fn query() -> Result<Self> {
        let info = crate::win32::nt::query_file_cache_information()?;
        Ok(Self {
            current: info.current_size as u64,
            peak: info.peak_size as u64,
        })
    }

    pub fn percent_of_peak(&self) -> Option<f64> {
        if self.peak > 0 {
            Some(self.current as f64 / self.peak as f64 * 100.0)
        } else {
            None
        }
    }

    pub fn header(&self) -> String {
        t!(
            "memory.system_working_set_peak",
            peak = MemoryStatus::format_bytes(self.peak),
        )
        .to_string()
    }

    pub fn summary(&self) -> String {
        t!(
            "memory.current",
            current = MemoryStatus::format_bytes(self.current),
            percent = self.percent_value_label(),
        )
        .to_string()
    }

    /// 占峰值比例的数值部分（如 "42.8"），用于嵌入其他文案。
    fn percent_value_label(&self) -> String {
        self.percent_of_peak()
            .map(|percent| format!("{percent:.1}"))
            .unwrap_or_else(|| "—".into())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MemoryStatus {
    pub memory_load: u32,
    pub total_phys: u64,
    pub avail_phys: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CommitStatus {
    pub limit: u64,
    pub used: u64,
}

impl CommitStatus {
    pub(crate) fn query() -> Result<Self> {
        let mut performance = PERFORMANCE_INFORMATION::default();
        unsafe {
            GetPerformanceInfo(
                &mut performance,
                std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
            )
            .context("GetPerformanceInfo failed")?;
        }
        let page = performance.PageSize as u64;
        Ok(Self {
            limit: (performance.CommitLimit as u64).saturating_mul(page),
            used: (performance.CommitTotal as u64).saturating_mul(page),
        })
    }
}

impl MemoryStatus {
    fn physical_status() -> Result<MEMORYSTATUSEX> {
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };

        unsafe {
            GlobalMemoryStatusEx(&mut status).context("GlobalMemoryStatusEx failed")?;
        }
        Ok(status)
    }

    /// 阈值监视只需物理内存负载，不查询系统提交量。
    pub(crate) fn query_load() -> Result<u32> {
        Ok(Self::physical_status()?.dwMemoryLoad)
    }

    pub fn query() -> Result<Self> {
        let status = Self::physical_status()?;
        Ok(Self {
            memory_load: status.dwMemoryLoad,
            total_phys: status.ullTotalPhys,
            avail_phys: status.ullAvailPhys,
        })
    }

    pub fn used_phys(&self) -> u64 {
        self.total_phys.saturating_sub(self.avail_phys)
    }

    pub fn format_bytes(bytes: u64) -> String {
        const GB: u64 = 1024 * 1024 * 1024;
        const MB: u64 = 1024 * 1024;

        if bytes >= GB {
            format!("{:.2} GB", bytes as f64 / GB as f64)
        } else {
            format!("{:.2} MB", bytes as f64 / MB as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::with_locale;

    fn sample_section(used_percent: f32) -> MemorySection {
        MemorySection {
            title: "物理内存".into(),
            total: 8 * 1024 * 1024 * 1024,
            used: 4 * 1024 * 1024 * 1024,
            avail: 4 * 1024 * 1024 * 1024,
            used_percent,
        }
    }

    #[test]
    fn threshold_load_is_a_percentage() {
        assert!(MemoryStatus::query_load().expect("read memory load") <= 100);
    }

    #[test]
    fn query_reads_physical_and_system_commit_memory() {
        let status = MemoryStatus::query().expect("read memory status");
        assert!(status.total_phys > 0);
        assert!(status.avail_phys <= status.total_phys);
        let commit = CommitStatus::query().expect("read system commit");
        assert!(commit.limit > 0);
        assert!(commit.used <= commit.limit);
    }

    #[test]
    fn system_working_set_ratio_uses_peak_and_handles_zero() {
        let working_set = SystemWorkingSet {
            current: 256,
            peak: 1024,
        };
        assert_eq!(working_set.percent_of_peak(), Some(25.0));
        assert_eq!(
            SystemWorkingSet {
                current: 0,
                peak: 0
            }
            .percent_of_peak(),
            None
        );
        assert_eq!(
            SystemWorkingSet {
                current: 0,
                peak: 1024
            }
            .percent_of_peak(),
            Some(0.0)
        );
    }

    #[test]
    fn query_reads_system_working_set() {
        let working_set = SystemWorkingSet::query().expect("read system working set");
        assert!(working_set.current <= working_set.peak);
    }

    #[test]
    fn format_bytes_uses_gb_and_mb() {
        assert_eq!(
            MemoryStatus::format_bytes(2 * 1024 * 1024 * 1024),
            "2.00 GB"
        );
        assert_eq!(MemoryStatus::format_bytes(512 * 1024 * 1024), "512.00 MB");
    }

    #[test]
    fn percent_label_rounds_and_handles_unavailable() {
        assert_eq!(sample_section(45.4).percent_label(), "45%");
        assert_eq!(sample_section(45.6).percent_label(), "46%");
        assert_eq!(MemorySection::unavailable("物理内存").percent_label(), "—");
    }

    #[test]
    fn usage_summary_formats_used_and_available_zh() {
        with_locale("zh-CN", || {
            let summary = sample_section(50.0).usage_summary();
            assert!(summary.contains("已用 4.00 GB"));
            assert!(summary.contains("可用 4.00 GB"));
            assert_eq!(MemorySection::unavailable("物理内存").usage_summary(), "—");
        });
    }

    #[test]
    fn usage_summary_formats_used_and_available_en() {
        with_locale("en", || {
            let summary = sample_section(50.0).usage_summary();
            assert!(summary.contains("Used 4.00 GB"));
            assert!(summary.contains("Available 4.00 GB"));
            assert_eq!(
                MemorySection::unavailable("Physical Memory").usage_summary(),
                "—"
            );
        });
    }
}
