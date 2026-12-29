//! 小组件没有独立 HWND。UIA 可阻塞在 Explorer 内，消息线程只收发普通值。

use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR, VariantClear,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCondition, TreeScope_Descendants,
    UIA_AutomationIdPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::BSTR;

const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const FALLBACK_WIDTH_96: i32 = 180;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    // HWND 是不透明的 USER 句柄，不传递指针或 COM 对象。Explorer 重启可能复用句柄。
    hwnd: usize,
    pid: u32,
    bar: RECT,
    notify_left: i32,
    dpi: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Board {
    Right(i32),
    Absent,
    Unavailable,
}

impl Target {
    fn classify(self, rect: RECT) -> Board {
        // UIA 和主线程的窗口矩形均为物理屏幕坐标，左侧入口不占用通知区旁的位置。
        let mid = self.bar.left + (self.bar.right - self.bar.left) / 2;
        if rect.right.saturating_sub(rect.left) <= 2
            || rect.bottom.saturating_sub(rect.top) <= 2
            || (rect.left < mid && rect.right < self.notify_left - 8)
        {
            Board::Absent
        } else {
            Board::Right(rect.left)
        }
    }

    fn left(self, board: Board) -> Option<i32> {
        match board {
            Board::Right(left) => Some(left),
            Board::Absent => None,
            Board::Unavailable => {
                let reserve = (FALLBACK_WIDTH_96 * self.dpi.max(96) + 48) / 96;
                Some(self.notify_left - reserve)
            }
        }
    }
}

#[derive(Default, PartialEq, Eq)]
enum Pending {
    #[default]
    Idle,
    Current,
    Obsolete,
}

#[derive(Default)]
pub(super) struct Widgets {
    worker: Option<Worker>,
    target: Option<Target>,
    cached: Option<(Instant, Board)>,
    pending: Pending,
}

impl Widgets {
    pub(super) fn invalidate(&mut self) {
        self.target = None;
        self.cached = None;
        // 最多一个请求在途；即使又切回相同窗口，也不能接收上一代的回复。
        if self.pending == Pending::Current {
            self.pending = Pending::Obsolete;
        }
    }

    /// 由原有刷新定时器驱动；收到回复后用最新的任务栏几何重新定位。
    pub(super) fn poll(&mut self) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        match worker.replies.try_recv() {
            Ok(board) => {
                if self.pending == Pending::Current {
                    self.cached = Some((Instant::now(), board));
                }
                self.pending = Pending::Idle;
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                self.pending = Pending::Idle;
                self.cached = None;
                true
            }
        }
    }

    pub(super) fn left(
        &mut self,
        taskbar: HWND,
        bar: RECT,
        notify_left: i32,
        dpi: i32,
    ) -> Option<i32> {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(taskbar, Some(&mut pid)) };
        let target = Target {
            hwnd: taskbar.0 as usize,
            pid,
            bar,
            notify_left,
            dpi,
        };
        if pid == 0 {
            self.invalidate();
            return target.left(Board::Unavailable);
        }
        self.lookup(target)
    }

    fn lookup(&mut self, target: Target) -> Option<i32> {
        if self.target != Some(target) {
            self.invalidate();
            self.target = Some(target);
        }
        let due = self
            .cached
            .is_none_or(|(at, _)| at.elapsed() >= REFRESH_INTERVAL);
        if due && self.pending == Pending::Idle {
            if self.worker.is_none() {
                self.worker = Worker::spawn();
            }
            if let Some(worker) = &self.worker {
                if worker.requests.try_send(target).is_ok() {
                    self.pending = Pending::Current;
                } else {
                    self.worker = None;
                    self.cached = None;
                }
            }
        }
        // 同一几何下刷新期间沿用上一次结果，避免每次查询都跳回预留位置。
        target.left(self.cached.map_or(Board::Unavailable, |(_, board)| board))
    }
}

struct Worker {
    requests: SyncSender<Target>,
    replies: Receiver<Board>,
}

impl Worker {
    fn channels() -> (Self, Receiver<Target>, SyncSender<Board>) {
        let (requests, rx) = mpsc::sync_channel(1);
        let (tx, replies) = mpsc::sync_channel(1);
        (Self { requests, replies }, rx, tx)
    }

    fn spawn() -> Option<Self> {
        let (worker, requests, replies) = Self::channels();
        // 不 join：销毁窗口状态时关闭通道，若 UIA 卡住也不阻塞程序退出。
        thread::Builder::new()
            .name("taskbar-uia".into())
            .spawn(move || {
                if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                    return;
                }
                for target in requests {
                    let board = probe(target).unwrap_or(Board::Unavailable);
                    if replies.send(board).is_err() {
                        break;
                    }
                }
                // UIA 接口及错误对象均已在本线程释放。
                unsafe { CoUninitialize() };
            })
            .ok()?;
        Some(worker)
    }
}

fn probe(target: Target) -> windows::core::Result<Board> {
    let uia: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
    let root = unsafe { uia.ElementFromHandle(HWND(target.hwnd as *mut _))? };
    let condition = automation_id_condition(&uia, "WidgetsButton")?;
    let found = match unsafe { root.FindFirst(TreeScope_Descendants, &condition) } {
        Ok(found) => found,
        // FindFirst 未命中返回 S_OK + NULL，windows 将空接口映射为 Error::empty()。
        Err(error) if error.code().is_ok() => return Ok(Board::Absent),
        Err(error) => return Err(error),
    };
    Ok(target.classify(unsafe { found.CurrentBoundingRectangle()? }))
}

fn automation_id_condition(
    uia: &IUIAutomation,
    automation_id: &str,
) -> windows::core::Result<IUIAutomationCondition> {
    let mut value = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    bstrVal: ManuallyDrop::new(BSTR::from(automation_id)),
                },
            }),
        },
    };
    let condition = unsafe { uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &value) };
    unsafe {
        let _ = VariantClear(&mut value);
    }
    condition
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Target = Target {
        hwnd: 1,
        pid: 2,
        bar: RECT {
            left: -2880,
            top: 1548,
            right: 0,
            bottom: 1620,
        },
        notify_left: -300,
        dpi: 144,
    };

    #[test]
    fn widgets_classify_physical_pixels_and_scale_only_the_fallback() {
        let right = RECT {
            left: -536,
            right: -300,
            ..TARGET.bar
        };
        let left = RECT {
            left: -2860,
            right: -2600,
            ..TARGET.bar
        };
        assert_eq!(TARGET.left(TARGET.classify(right)), Some(-536));
        assert_eq!(TARGET.left(TARGET.classify(left)), None);
        assert_eq!(TARGET.left(Board::Unavailable), Some(-570));
        let unscaled = Target { dpi: 96, ..TARGET };
        assert_eq!(unscaled.left(Board::Unavailable), Some(-480));
    }

    #[test]
    fn widgets_discard_cache_when_worker_disconnects() {
        let (worker, requests, replies) = Worker::channels();
        let mut widgets = Widgets {
            worker: Some(worker),
            ..Widgets::default()
        };
        assert_eq!(widgets.lookup(TARGET), Some(-570));
        requests.try_recv().unwrap();
        replies.try_send(Board::Absent).unwrap();
        assert!(widgets.poll());
        assert_eq!(widgets.lookup(TARGET), None);
        drop(replies);
        assert!(widgets.poll());
        let (replacement, requests, replies) = Worker::channels();
        widgets.worker = Some(replacement);
        assert_eq!(widgets.lookup(TARGET), Some(-570));
        requests.try_recv().unwrap();
        replies.try_send(Board::Right(-510)).unwrap();
        assert!(widgets.poll());
        assert_eq!(widgets.lookup(TARGET), Some(-510));
    }

    #[test]
    fn widgets_coalesce_and_reject_late_results_after_restart_or_disable() {
        let (worker, requests, replies) = Worker::channels();
        let mut widgets = Widgets {
            worker: Some(worker),
            ..Widgets::default()
        };
        assert_eq!(widgets.lookup(TARGET), Some(-570));
        assert_eq!(requests.try_recv().unwrap().pid, TARGET.pid);
        let replacement = Target { pid: 3, ..TARGET };
        assert_eq!(widgets.lookup(replacement), Some(-570));
        assert_eq!(widgets.lookup(replacement), Some(-570));
        assert!(matches!(requests.try_recv(), Err(TryRecvError::Empty)));
        replies.try_send(Board::Right(-500)).unwrap();
        assert!(widgets.poll());
        assert_eq!(widgets.lookup(replacement), Some(-570));
        assert_eq!(requests.try_recv().unwrap().pid, replacement.pid);
        widgets.invalidate();
        replies.try_send(Board::Absent).unwrap();
        assert!(widgets.poll());
        assert_eq!(widgets.lookup(replacement), Some(-570));
        requests.try_recv().unwrap();
        replies.try_send(Board::Right(-550)).unwrap();
        assert!(widgets.poll());
        assert_eq!(widgets.lookup(replacement), Some(-550));
        let moved = Target {
            notify_left: -420,
            ..replacement
        };
        assert_eq!(widgets.lookup(moved), Some(-690));
    }
}
