//! 通过 Mount Manager 枚举 `\\??\\Volume{GUID}` 并刷写卷缓存（对齐 Mem Reduct 路径）。

use std::collections::HashSet;
use std::mem::size_of;

use anyhow::{Context, Result, bail};
use rust_i18n::t;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::PCWSTR;

use crate::log;
use crate::win32::handle::OwnedWin32Handle;
use crate::win32::nt::{flush_volume_handle, open_volume_symbolic_link};

const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

const MOUNTMGR_DOS_DEVICE_NAME: &str = "\\\\.\\MountPointManager";
const MOUNTMGRCONTROLTYPE: u32 = b'm' as u32;
const METHOD_BUFFERED: u32 = 0;
const FILE_ANY_ACCESS: u32 = 0;
const IOCTL_MOUNTMGR_QUERY_POINTS: u32 =
    ctl_code(MOUNTMGRCONTROLTYPE, 2, METHOD_BUFFERED, FILE_ANY_ACCESS);
const INITIAL_MOUNT_POINTS_BUFFER: usize = 16 * 1024;
// 限制异常 Size 和挂载点持续变化时的重试开销。
const MAX_MOUNT_POINTS_BUFFER: usize = 16 * 1024 * 1024;
const MAX_MOUNT_POINTS_ATTEMPTS: usize = 12;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

/// Mount Manager `MOUNTMGR_MOUNT_POINT`（与 `mountmgr.h` 布局一致）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MountMgrMountPoint {
    symbolic_link_name_offset: u32,
    symbolic_link_name_length: u16,
    unique_id_offset: u32,
    unique_id_length: u16,
    device_name_offset: u32,
    device_name_length: u16,
}

/// Mount Manager `MOUNTMGR_MOUNT_POINTS` 头部。
#[repr(C)]
struct MountMgrMountPointsHeader {
    size: u32,
    number_of_mount_points: u32,
}

/// 待刷写的卷目标。
#[derive(Clone, Debug, PartialEq, Eq)]
struct VolumeFlushTarget {
    label: String,
    symbolic_link: Vec<u16>,
}

/// 一次 Mount Manager 枚举结果，可在 UI 线程间共享并逐卷刷写。
#[derive(Debug)]
pub struct VolumeFlushSession {
    targets: Vec<VolumeFlushTarget>,
}

impl VolumeFlushSession {
    /// 枚举当前系统中所有应刷写的卷。
    pub fn open() -> Result<Self> {
        Ok(Self {
            targets: collect_volume_targets()?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn len(&self) -> usize {
        self.targets.len()
    }

    pub fn label(&self, index: usize) -> &str {
        &self.targets[index].label
    }

    pub fn flush(&self, index: usize) -> Result<()> {
        flush_volume_cache(&self.targets[index])
    }
}

/// 批量刷写卷缓存的结果摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeFlushReport {
    pub succeeded: usize,
    pub failed: Vec<String>,
}

impl VolumeFlushReport {
    pub fn is_success(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn record(&mut self, label: &str, result: Result<()>) {
        match result {
            Ok(()) => self.succeeded += 1,
            Err(error) => {
                log_volume_failure(label, &error);
                self.failed.push(label.to_string());
            }
        }
    }
}

/// 枚举卷标签列表（供 UI 展示进度时使用）。
pub fn list_volume_flush_targets() -> Result<Vec<String>> {
    let session = VolumeFlushSession::open()?;
    Ok((0..session.len())
        .map(|index| session.label(index).to_string())
        .collect())
}

/// 刷写 `session` 中的全部卷，并在每卷开始前调用 `on_progress(current, total, label)`。
pub fn flush_volume_session(
    session: &VolumeFlushSession,
    mut on_progress: impl FnMut(usize, usize, &str),
) -> VolumeFlushReport {
    let mut report = VolumeFlushReport::default();
    let total = session.len();

    for index in 0..total {
        let label = session.label(index);
        on_progress(index + 1, total, label);
        report.record(label, session.flush(index));
    }

    report
}

/// 打开 session 并刷写全部卷（无 UI 进度回调）。
pub fn flush_all_volume_caches() -> Result<VolumeFlushReport> {
    let session = VolumeFlushSession::open()?;
    Ok(flush_volume_session(&session, |_, _, _| {}))
}

/// 将刷写报告转为步骤结果：所有目标成功，或无卷可刷时视为成功。
pub fn complete_volume_flush(report: VolumeFlushReport) -> Result<()> {
    log_volume_flush_summary(&report);

    if report.is_success() {
        Ok(())
    } else {
        let volumes = report.failed.join(", ");
        bail!(t!("optimize.volume_flush_failed", volumes = volumes))
    }
}

fn collect_volume_targets() -> Result<Vec<VolumeFlushTarget>> {
    let mut targets: Vec<_> = query_mount_points()?
        .into_iter()
        .map(|symbolic_link| VolumeFlushTarget {
            label: volume_display_label(&symbolic_link),
            symbolic_link,
        })
        .collect();
    targets.sort_unstable_by(|a, b| a.label.cmp(&b.label));
    Ok(targets)
}

fn flush_volume_cache(target: &VolumeFlushTarget) -> Result<()> {
    let handle = open_volume_symbolic_link(&target.symbolic_link)
        .with_context(|| format!("open volume {}", target.label))?;

    flush_volume_handle(&handle).with_context(|| format!("flush volume {}", target.label))
}

fn log_volume_failure(label: &str, error: &anyhow::Error) {
    log::write(&format!(
        "[optimize] modified file cache volume {label}: failed: {error:#}"
    ));
}

fn log_volume_flush_summary(report: &VolumeFlushReport) {
    if report.failed.is_empty() {
        return;
    }

    let failed = report.failed.join(", ");
    if report.succeeded > 0 {
        log::write(&format!(
            "[optimize] modified file cache partial success: {} succeeded, {} failed ({failed})",
            report.succeeded,
            report.failed.len()
        ));
    } else {
        log::write(&format!(
            "[optimize] modified file cache all volumes failed ({failed})"
        ));
    }
}

fn query_mount_points() -> Result<Vec<Vec<u16>>> {
    let mount_mgr = open_mount_manager()?;
    let buffer = query_mount_points_buffer(mount_mgr.raw())?;
    parse_volume_symbolic_links(&buffer)
}

fn open_mount_manager() -> Result<OwnedWin32Handle> {
    let wide = super::wide_null(MOUNTMGR_DOS_DEVICE_NAME);

    unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map(|handle| unsafe { OwnedWin32Handle::from_raw(handle) })
    .context("open MountPointManager")
}

fn query_mount_points_buffer(mount_mgr: HANDLE) -> Result<Vec<u8>> {
    let input = MountMgrMountPoint::default();
    query_mount_points_with(|buffer, bytes_returned| unsafe {
        DeviceIoControl(
            mount_mgr,
            IOCTL_MOUNTMGR_QUERY_POINTS,
            Some((&input as *const MountMgrMountPoint).cast()),
            size_of::<MountMgrMountPoint>() as u32,
            Some(buffer.as_mut_ptr().cast()),
            buffer.len() as u32,
            Some(bytes_returned),
            None,
        )
    })
}

fn query_mount_points_with(
    mut query: impl FnMut(&mut [u8], &mut u32) -> windows::core::Result<()>,
) -> Result<Vec<u8>> {
    let mut buffer = vec![0u8; INITIAL_MOUNT_POINTS_BUFFER];
    for attempt in 1..=MAX_MOUNT_POINTS_ATTEMPTS {
        let mut returned = 0;
        match query(&mut buffer, &mut returned) {
            Ok(()) => {
                if returned as usize > buffer.len() {
                    bail!("mount points byte count exceeds buffer");
                }
                buffer.truncate(returned as usize);
                return Ok(buffer);
            }
            Err(error)
                if error.code() == ERROR_MORE_DATA.to_hresult()
                    || error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(error) => return Err(error).context("IOCTL_MOUNTMGR_QUERY_POINTS failed"),
        }

        // 失败时 returned 仅表示已写入的字节数；所需长度在头部的 Size 字段。
        if attempt == MAX_MOUNT_POINTS_ATTEMPTS {
            break;
        }
        let partial = buffer
            .get(..returned as usize)
            .context("mount points byte count exceeds buffer")?;
        let next = match partial.first_chunk::<4>() {
            Some(size) => u32::from_le_bytes(*size) as usize,
            None => (buffer.len() * 2).min(MAX_MOUNT_POINTS_BUFFER),
        };
        if next <= buffer.len() || next > MAX_MOUNT_POINTS_BUFFER {
            bail!("invalid or excessive mount points buffer size: {next}");
        }
        buffer.resize(next, 0);
    }
    bail!("IOCTL_MOUNTMGR_QUERY_POINTS exceeded retry limit")
}

fn parse_volume_symbolic_links(buffer: &[u8]) -> Result<Vec<Vec<u16>>> {
    let header_size = size_of::<MountMgrMountPointsHeader>();
    let header = buffer
        .get(..header_size)
        .context("mount points header truncated")?;
    // 两个 repr(C) 结构只含整数；先检查完整长度，驱动返回的地址不保证对齐。
    let header = unsafe {
        header
            .as_ptr()
            .cast::<MountMgrMountPointsHeader>()
            .read_unaligned()
    };
    let buffer = buffer
        .get(..header.size as usize)
        .context("mount points buffer size mismatch")?;
    let entry_size = size_of::<MountMgrMountPoint>();
    let entries_end = (header.number_of_mount_points as usize)
        .checked_mul(entry_size)
        .and_then(|bytes| header_size.checked_add(bytes))
        .context("mount point count overflow")?;
    let entries = buffer
        .get(header_size..entries_end)
        .context("mount points table truncated")?;

    let field = |offset: u32, length: u16| -> Result<&[u8]> {
        if length == 0 {
            return Ok(&[]);
        }
        let start = offset as usize;
        if start < entries_end {
            bail!("mount point data overlaps table");
        }
        buffer
            .get(start..)
            .and_then(|data| data.get(..length as usize))
            .context("mount point data out of range")
    };

    let mut paths = HashSet::new();
    let mut ids = HashSet::new();
    let mut links = Vec::new();
    for entry in entries.chunks_exact(entry_size) {
        let point = unsafe { entry.as_ptr().cast::<MountMgrMountPoint>().read_unaligned() };
        let name = field(
            point.symbolic_link_name_offset,
            point.symbolic_link_name_length,
        )?;
        let id = field(point.unique_id_offset, point.unique_id_length)?;
        if !matches!(name.len(), 96 | 98) {
            continue;
        }
        let mut units = [0u16; 49];
        let chars = &mut units[..name.len() / 2];
        for (unit, bytes) in chars.iter_mut().zip(name.as_chunks::<2>().0) {
            *unit = u16::from_le_bytes(*bytes);
        }
        if !is_volume_name_wide(chars) {
            continue;
        }

        // UniqueId 是任意二进制串。仅卷 GUID 参与去重，盘符不能抢占卷标识。
        let new_path = paths.insert(name);
        let new_id = id.is_empty() || ids.insert(id);
        if new_path && new_id {
            links.push(chars.to_vec());
        }
    }
    Ok(links)
}

/// `MOUNTMGR_IS_VOLUME_NAME` 的 Rust 实现（`mountmgr.h`）。
fn is_volume_name_wide(chars: &[u16]) -> bool {
    let len_bytes = chars.len() * 2;
    let len_ok = len_bytes == 96 || (len_bytes == 98 && chars.get(48) == Some(&(b'\\' as u16)));
    if !len_ok || chars.len() < 48 {
        return false;
    }

    chars[0] == b'\\' as u16
        && (chars[1] == b'?' as u16 || chars[1] == b'\\' as u16)
        && chars[2] == b'?' as u16
        && chars[3] == b'\\' as u16
        && chars[4] == b'V' as u16
        && chars[5] == b'o' as u16
        && chars[6] == b'l' as u16
        && chars[7] == b'u' as u16
        && chars[8] == b'm' as u16
        && chars[9] == b'e' as u16
        && chars[10] == b'{' as u16
        && chars[19] == b'-' as u16
        && chars[24] == b'-' as u16
        && chars[29] == b'-' as u16
        && chars[34] == b'-' as u16
        && chars[47] == b'}' as u16
}

fn wide_to_string(chars: &[u16]) -> String {
    String::from_utf16_lossy(chars)
}

fn volume_display_label(symbolic_link: &[u16]) -> String {
    let text = wide_to_string(symbolic_link);
    text.strip_prefix("\\??\\")
        .or_else(|| text.strip_prefix("\\\\?\\"))
        .unwrap_or(text.as_str())
        .trim_end_matches('\\')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume_guid_wide() -> Vec<u16> {
        "\\??\\Volume{11111111-2222-3333-4444-555555555555}"
            .encode_utf16()
            .collect()
    }

    fn sample_mount_points_buffer() -> Vec<u8> {
        mount_points_buffer(&[(&volume_guid_wide(), &[])])
    }

    fn mount_points_buffer(points: &[(&[u16], &[u8])]) -> Vec<u8> {
        let header_size = size_of::<MountMgrMountPointsHeader>();
        let entry_size = size_of::<MountMgrMountPoint>();
        let mut buffer = vec![0u8; header_size + entry_size * points.len()];
        buffer[4..8].copy_from_slice(&(points.len() as u32).to_le_bytes());
        for (index, &(link, id)) in points.iter().enumerate() {
            let entry = header_size + index * entry_size;
            let offset = buffer.len() as u32;
            buffer[entry..entry + 4].copy_from_slice(&offset.to_le_bytes());
            buffer[entry + 4..entry + 6]
                .copy_from_slice(&(std::mem::size_of_val(link) as u16).to_le_bytes());
            buffer.extend(link.iter().flat_map(|c| c.to_le_bytes()));
            if !id.is_empty() {
                let offset = buffer.len() as u32;
                buffer[entry + 8..entry + 12].copy_from_slice(&offset.to_le_bytes());
                buffer[entry + 12..entry + 14].copy_from_slice(&(id.len() as u16).to_le_bytes());
                buffer.extend_from_slice(id);
            }
        }
        let size = buffer.len() as u32;
        buffer[..4].copy_from_slice(&size.to_le_bytes());
        buffer
    }

    #[test]
    fn mount_points_query_uses_size_and_retries_when_list_grows() {
        let link = volume_guid_wide();
        let response = mount_points_buffer(&[(&link, &[0xff; 40_001])]);
        let mut calls = 0;
        let buffer = query_mount_points_with(|buffer, returned| {
            calls += 1;
            match calls {
                1 => Err(windows::core::Error::from_hresult(
                    ERROR_INSUFFICIENT_BUFFER.to_hresult(),
                )),
                2 => {
                    assert!(
                        buffer.len() > INITIAL_MOUNT_POINTS_BUFFER && buffer.len() < response.len()
                    );
                    buffer[..8].copy_from_slice(&response[..8]);
                    *returned = 8;
                    Err(windows::core::Error::from_hresult(
                        ERROR_MORE_DATA.to_hresult(),
                    ))
                }
                _ => {
                    assert_eq!(buffer.len(), response.len());
                    buffer.copy_from_slice(&response);
                    *returned = response.len() as u32;
                    Ok(())
                }
            }
        })
        .unwrap();
        assert_eq!(parse_volume_symbolic_links(&buffer).unwrap(), vec![link]);
    }

    #[test]
    fn mount_points_query_rejects_invalid_sizes_and_unrelated_errors() {
        for size in [0, INITIAL_MOUNT_POINTS_BUFFER as u32, u32::MAX] {
            let result = query_mount_points_with(|buffer, returned| {
                buffer[..4].copy_from_slice(&size.to_le_bytes());
                *returned = 4;
                Err(windows::core::Error::from_hresult(
                    ERROR_MORE_DATA.to_hresult(),
                ))
            });
            assert!(result.is_err());
        }
        assert!(
            query_mount_points_with(|_, returned| {
                *returned = u32::MAX;
                Ok(())
            })
            .is_err()
        );
        let denied = windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult();
        let error = query_mount_points_with(|_, _| Err(windows::core::Error::from_hresult(denied)))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<windows::core::Error>().unwrap().code(),
            denied
        );
    }

    #[test]
    fn mount_points_query_stops_when_size_never_stabilizes() {
        let mut attempts = 0;
        let result = query_mount_points_with(|buffer, returned| {
            attempts += 1;
            assert!(attempts <= MAX_MOUNT_POINTS_ATTEMPTS);
            let size = buffer.len() as u32 + 8;
            buffer[..4].copy_from_slice(&size.to_le_bytes());
            *returned = 4;
            Err(windows::core::Error::from_hresult(
                ERROR_MORE_DATA.to_hresult(),
            ))
        });
        assert!(result.is_err());
        assert!(attempts > 1);
    }

    #[test]
    fn parse_mount_points_deduplicates_binary_ids_and_paths() {
        let links = [1, 2, 3, 4, 5].map(|n| {
            let mut link = volume_guid_wide();
            link[11] = u16::from(b'0' + n);
            link
        });
        let drive: Vec<_> = r"\??\C:".encode_utf16().collect();
        let id = &[0xff, 0, 1];
        let buffer = mount_points_buffer(&[
            (&drive, id),
            (&links[0], id),
            (&links[1], id),
            (&links[1], &[]),
            (&links[2], &[0xff, 0, 2]),
            (&links[3], &[]),
            (&links[3], &[]),
            (&links[4], &[]),
        ]);
        let [first, _, third, fourth, fifth] = links;
        assert_eq!(
            parse_volume_symbolic_links(&buffer).unwrap(),
            vec![first, third, fourth, fifth]
        );
    }

    #[test]
    fn parse_mount_points_rejects_truncated_table_and_invalid_id_ranges() {
        assert!(parse_volume_symbolic_links(&[0; 7]).is_err());
        let mut buffer = sample_mount_points_buffer();
        buffer[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_volume_symbolic_links(&buffer).is_err());

        let mut buffer = mount_points_buffer(&[(&volume_guid_wide(), &[0xff, 0, 1])]);
        let end = buffer.len() as u32;
        buffer.extend_from_slice(&[0; 4]);
        let offset = size_of::<MountMgrMountPointsHeader>() + 8;
        for invalid in [0, 8, end - 2, u32::MAX] {
            buffer[offset..offset + 4].copy_from_slice(&invalid.to_le_bytes());
            assert!(parse_volume_symbolic_links(&buffer).is_err());
        }
    }

    #[test]
    fn is_volume_name_matches_mountmgr_macro() {
        assert!(is_volume_name_wide(&volume_guid_wide()));
        assert!(!is_volume_name_wide(
            &"C:\\".encode_utf16().collect::<Vec<_>>()
        ));
    }

    #[test]
    fn volume_display_label_strips_prefix() {
        let label = volume_display_label(&volume_guid_wide());
        assert_eq!(label, "Volume{11111111-2222-3333-4444-555555555555}");
    }

    #[test]
    fn parse_mount_points_honors_declared_size() {
        let links = parse_volume_symbolic_links(&sample_mount_points_buffer()).expect("parse");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0], volume_guid_wide());
    }

    #[test]
    fn parse_mount_points_accepts_unaligned_utf16() {
        let mut buffer = sample_mount_points_buffer();
        let entry_offset = size_of::<MountMgrMountPointsHeader>();
        let old_offset =
            u32::from_le_bytes(buffer[entry_offset..entry_offset + 4].try_into().unwrap()) as usize;
        buffer.insert(old_offset, 0);
        let len = buffer.len() as u32;
        buffer[..4].copy_from_slice(&len.to_le_bytes());
        buffer[entry_offset..entry_offset + 4]
            .copy_from_slice(&((old_offset + 1) as u32).to_le_bytes());
        assert_eq!(
            parse_volume_symbolic_links(&buffer).unwrap(),
            vec![volume_guid_wide()]
        );
    }

    #[test]
    fn parse_mount_points_rejects_inconsistent_size() {
        let mut buffer = sample_mount_points_buffer();
        let inflated_size = (buffer.len() as u32).saturating_add(8);
        buffer[..4].copy_from_slice(&inflated_size.to_le_bytes());
        assert!(parse_volume_symbolic_links(&buffer).is_err());
    }

    #[test]
    fn volume_flush_report_success_rules() {
        assert!(
            !VolumeFlushReport {
                succeeded: 1,
                failed: vec!["Volume{x}".into()],
            }
            .is_success()
        );
        assert!(
            complete_volume_flush(VolumeFlushReport {
                succeeded: 1,
                failed: vec!["Volume{x}".into()],
            })
            .is_err()
        );
        assert!(VolumeFlushReport::default().is_success());
        assert!(
            !VolumeFlushReport {
                succeeded: 0,
                failed: vec!["Volume{x}".into()],
            }
            .is_success()
        );
    }

    #[test]
    fn volume_flush_report_record_tracks_failures() {
        let mut report = VolumeFlushReport::default();
        report.record("Volume{a}", Ok(()));
        report.record("Volume{b}", Err(anyhow::anyhow!("boom")));
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, vec!["Volume{b}".to_string()]);
    }
}
