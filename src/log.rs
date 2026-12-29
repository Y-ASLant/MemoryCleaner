//! 诊断日志模块。
//!
//! - `log_msg`：始终写 Windows 调试流（DebugView）与 stderr
//! - `write`：仅在托盘「调试日志」开启时追加 `App.log`（默认关闭）
//! - 单个 `App.log` 上限 [`MAX_LOG_FILE_BYTES`]（2 MiB），超出丢弃最旧行

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);
static LOG_FILE_ERROR_REPORTED: AtomicBool = AtomicBool::new(false);
static LOG_STATE: Mutex<LogState> = Mutex::new(LogState { last_purge: 0 });

/// 丢弃时间戳 `[unix_secs.millis]` 早于此保留期的日志行。
pub const LOG_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;
/// 单个 `App.log` 文件字节上限；超出后保留尾部新内容。
pub const MAX_LOG_FILE_BYTES: usize = 2 * 1024 * 1024;
const TRIM_TARGET_BYTES: usize = MAX_LOG_FILE_BYTES * 3 / 4;
const LOG_PURGE_INTERVAL_SECS: u64 = 60 * 60;
const MAX_UNTIMESTAMPED_LOG_LINES: usize = 256;
const MAX_UNTIMESTAMPED_LOG_BYTES: usize = 64 * 1024;

struct LogState {
    last_purge: u64,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OutputDebugStringA(lp_output_string: *const u8);
}

fn write_debug_output(msg: &str) {
    let bytes = format!("{msg}\n\0").into_bytes();
    unsafe {
        OutputDebugStringA(bytes.as_ptr());
    }
    eprintln!("{msg}");
}

/// 向 Windows 调试流写诊断信息（可用 DebugView 查看）；
/// 若已附着 stderr，同时写入 stderr。
/// 文件落盘仍受 `set_debug_enabled` 控制（默认关闭）。
pub fn log_msg(msg: &str) {
    write_debug_output(msg);
    write(msg);
}

pub fn set_debug_enabled(enabled: bool) {
    DEBUG_ENABLED.store(enabled, Ordering::Relaxed);
    if enabled {
        if let Ok(mut state) = LOG_STATE.lock() {
            state.last_purge = 0;
        }
        LOG_FILE_ERROR_REPORTED.store(false, Ordering::Relaxed);
    }
}

pub fn log_file_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("App.log")))
        .unwrap_or_else(|| PathBuf::from("App.log"))
}

pub(crate) fn parse_line_timestamp(line: &str) -> Option<u64> {
    let inner = line.strip_prefix('[')?.split(']').next()?;
    inner.split('.').next()?.parse().ok()
}

/// 保留不超过 `max_bytes` 的尾部内容，并尽量对齐到行首。
pub(crate) fn trim_to_max_bytes(content: &str, max_bytes: usize) -> &str {
    if content.len() <= max_bytes {
        return content;
    }
    let mut start = content.ceil_char_boundary(content.len() - max_bytes);
    if content.as_bytes()[start - 1] != b'\n' {
        // 起点落在行中：丢弃半行，从下一完整行开始。
        if let Some(rel) = content[start..].find('\n') {
            start += rel + 1;
        }
    }
    &content[start..]
}

fn retained_log_content(content: &str, now: u64) -> Option<String> {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut keep_untimestamped = vec![false; lines.len()];
    let mut untimestamped_lines = 0usize;
    let mut untimestamped_bytes = 0usize;

    for (index, line) in lines.iter().enumerate().rev() {
        if line.trim().is_empty() || parse_line_timestamp(line).is_some() {
            continue;
        }
        let next_bytes = untimestamped_bytes.saturating_add(line.len());
        if untimestamped_lines < MAX_UNTIMESTAMPED_LOG_LINES
            && next_bytes <= MAX_UNTIMESTAMPED_LOG_BYTES
        {
            keep_untimestamped[index] = true;
            untimestamped_lines += 1;
            untimestamped_bytes = next_bytes;
        }
    }

    let cutoff = now.saturating_sub(LOG_RETENTION_SECS);
    let mut kept = String::with_capacity(content.len());
    let mut changed = false;
    for (index, line) in lines.into_iter().enumerate() {
        if line.trim().is_empty() {
            changed = true;
            continue;
        }
        match parse_line_timestamp(line) {
            Some(timestamp) if timestamp < cutoff => changed = true,
            Some(_) => kept.push_str(line),
            None if keep_untimestamped[index] => kept.push_str(line),
            None => changed = true,
        }
    }

    if kept.len() > MAX_LOG_FILE_BYTES {
        let discarded = kept.len() - trim_to_max_bytes(&kept, TRIM_TARGET_BYTES).len();
        kept.drain(..discarded);
        changed = true;
    }

    changed.then_some(kept)
}

fn remove_log_file(path: &Path) -> io::Result<()> {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    Ok(())
}

fn rewrite_log_file(path: &Path, content: &str) -> io::Result<()> {
    if content.is_empty() {
        return remove_log_file(path);
    }
    let mut file = OpenOptions::new().write(true).truncate(true).open(path)?;
    file.write_all(content.as_bytes())
}

fn maintain_log(path: &Path, purge_at: Option<u64>) -> io::Result<()> {
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let oversized = len > MAX_LOG_FILE_BYTES as u64;
    if !oversized && purge_at.is_none() {
        return Ok(());
    }

    // 多读前一个字节，区分截断行和恰好从行首开始的尾部。
    let mut file = std::fs::File::open(path)?;
    let count = if oversized {
        let count = TRIM_TARGET_BYTES + 1;
        file.seek(SeekFrom::End(-(count as i64)))?;
        count
    } else {
        len as usize
    };
    let mut bytes = Vec::with_capacity(count);
    file.take(count as u64).read_to_end(&mut bytes)?;
    let start = if oversized {
        bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    } else {
        0
    };
    // 非法字节替换成 U+FFFD 后可能变长，仍按编码后的字节数限制大小。
    let text = String::from_utf8_lossy(&bytes[start..]);
    let limit = if oversized || text.len() > MAX_LOG_FILE_BYTES {
        TRIM_TARGET_BYTES
    } else {
        MAX_LOG_FILE_BYTES
    };
    let tail = trim_to_max_bytes(&text, limit);
    if let Some(now) = purge_at
        && let Some(kept) = retained_log_content(tail, now)
    {
        return rewrite_log_file(path, &kept);
    }
    if oversized || matches!(text, std::borrow::Cow::Owned(_)) {
        rewrite_log_file(path, tail)?;
    }
    Ok(())
}

fn timestamp() -> (String, u64) {
    let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return ("unknown".into(), 0);
    };
    let secs = duration.as_secs();
    (format!("{secs}.{:03}", duration.subsec_millis()), secs)
}

fn purge_due(last_purge: u64, now: u64) -> bool {
    last_purge == 0 || now < last_purge || now.saturating_sub(last_purge) >= LOG_PURGE_INTERVAL_SECS
}

fn append_log_line(path: &Path, line: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line)
}

fn report_log_file_error(error: &io::Error) {
    if !LOG_FILE_ERROR_REPORTED.swap(true, Ordering::Relaxed) {
        write_debug_output(&format!("[log] file output failed: {error}"));
    }
}

pub(crate) fn debug_enabled() -> bool {
    DEBUG_ENABLED.load(Ordering::Relaxed)
}

/// 调试日志开启时，向 `App.log` 追加一行（默认关闭；单文件 ≤ 2 MiB）。
pub fn write(msg: &str) {
    if !debug_enabled() {
        return;
    }

    let Ok(mut state) = LOG_STATE.lock() else {
        write_debug_output("[log] file output lock poisoned");
        return;
    };

    let (timestamp, now) = timestamp();
    let path = log_file_path();
    let mut succeeded = true;
    if purge_due(state.last_purge, now) {
        state.last_purge = now;
        if let Err(error) = maintain_log(&path, Some(now)) {
            report_log_file_error(&error);
            succeeded = false;
        }
    }

    let line = format!("[{timestamp}] {msg}\n");
    if let Err(error) = append_log_line(&path, line.as_bytes()) {
        report_log_file_error(&error);
        succeeded = false;
    } else if let Err(error) = maintain_log(&path, None) {
        report_log_file_error(&error);
        succeeded = false;
    }
    if succeeded {
        LOG_FILE_ERROR_REPORTED.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_line_timestamp_reads_unix_prefix() {
        assert_eq!(
            parse_line_timestamp("[1700000000.123] hello\n"),
            Some(1_700_000_000)
        );
        assert_eq!(parse_line_timestamp("no timestamp"), None);
    }

    #[test]
    fn purge_is_throttled_after_the_first_write() {
        assert!(purge_due(0, 100));
        assert!(!purge_due(100, 100 + LOG_PURGE_INTERVAL_SECS - 1));
        assert!(purge_due(100, 100 + LOG_PURGE_INTERVAL_SECS));
        assert!(purge_due(200, 100));
    }

    #[test]
    fn retention_removes_stale_timestamped_lines() {
        let now = LOG_RETENTION_SECS + 100;
        let content = format!("[1.000] stale\n[{now}.000] current\n");
        let retained = retained_log_content(&content, now).expect("content should change");
        assert_eq!(retained, format!("[{now}.000] current\n"));
    }

    #[test]
    fn retention_bounds_untimestamped_content() {
        let content: String = (0..300)
            .map(|index| format!("malformed-{index}\n"))
            .collect();
        let retained = retained_log_content(&content, 1).expect("content should be bounded");
        assert_eq!(retained.lines().count(), MAX_UNTIMESTAMPED_LOG_LINES);
        assert!(!retained.contains("malformed-0\n"));
        assert!(retained.contains("malformed-299\n"));
    }

    #[test]
    fn retention_drops_oversized_untimestamped_line() {
        let content = "x".repeat(MAX_UNTIMESTAMPED_LOG_BYTES + 1);
        let retained = retained_log_content(&content, 1).expect("content should be bounded");
        assert!(retained.is_empty());
    }

    #[test]
    fn trim_to_max_bytes_keeps_tail_on_line_boundary() {
        let content = "aaaa\nbbbb\ncccc\n";
        assert_eq!(trim_to_max_bytes(content, content.len()), content);
        assert_eq!(trim_to_max_bytes(content, 10), "bbbb\ncccc\n");
        assert_eq!(trim_to_max_bytes(content, 5), "cccc\n");
    }

    #[test]
    fn oversized_logs_keep_newest_complete_lines_and_leave_write_headroom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("App.log");
        let mut log = "[1.000] ".to_owned();
        log.push_str(&"a".repeat(MAX_LOG_FILE_BYTES - log.len() - 1));
        log.push('\n');
        std::fs::write(&path, &log).unwrap();
        maintain_log(&path, None).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            MAX_LOG_FILE_BYTES as u64
        );

        let newest = "[2.000] 完成\n".repeat(TRIM_TARGET_BYTES / "[2.000] 完成\n".len());
        log.push_str(&newest);
        append_log_line(&path, newest.as_bytes()).unwrap();
        maintain_log(&path, None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newest);
        assert_eq!(retained_log_content(&log, 2).unwrap(), newest);
        append_log_line(&path, b"next\n").unwrap();
        maintain_log(&path, None).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            (newest.len() + 5) as u64
        );
    }

    #[test]
    fn invalid_utf8_cannot_disable_log_rotation_or_retention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("App.log");
        let mut bytes = vec![0xff; MAX_LOG_FILE_BYTES];
        bytes
            .extend_from_slice(b"\n[1.000] obsolete\n[999999.000] bad \xff\n[999999.001] latest\n");
        std::fs::write(&path, bytes).unwrap();
        maintain_log(&path, None).unwrap();
        let rotated = std::fs::read_to_string(&path).unwrap();
        assert!(rotated.len() <= TRIM_TARGET_BYTES);
        assert!(rotated.ends_with("[999999.001] latest\n"));
        append_log_line(&path, b"[999999.002] incomplete \xe4\xb8").unwrap();
        maintain_log(&path, Some(999999)).unwrap();
        let purged = std::fs::read_to_string(&path).unwrap();
        assert!(!purged.contains("obsolete"));
        assert!(purged.contains("latest") && purged.contains("incomplete"));
    }

    #[test]
    fn trim_inside_utf8_keeps_the_next_complete_line() {
        let content = "清理\n完成\n";
        assert_eq!(trim_to_max_bytes(content, content.len() - 1), "完成\n");
        assert_eq!(trim_to_max_bytes("清理", 5), "理");
    }

    #[test]
    fn append_returns_unwritable_destination_error() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        assert!(append_log_line(directory.path(), b"log line\n").is_err());
    }
}
