use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Memory::{
    CreateMemoryResourceNotification, HighMemoryResourceNotification, LowMemoryResourceNotification,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::tray::{CommandTx, TrayCommand};
use crate::win32::handle::OwnedWin32Handle;

/// 持有 Windows 内存资源通知句柄。
struct MemoryNotification(OwnedWin32Handle);

impl MemoryNotification {
    fn create_low() -> Result<Self> {
        unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) }
            .map(|handle| Self(unsafe { OwnedWin32Handle::from_raw(handle) }))
            .context("CreateMemoryResourceNotification(LowMemoryResourceNotification) failed")
    }

    fn create_high() -> Result<Self> {
        unsafe { CreateMemoryResourceNotification(HighMemoryResourceNotification) }
            .map(|handle| Self(unsafe { OwnedWin32Handle::from_raw(handle) }))
            .context("CreateMemoryResourceNotification(HighMemoryResourceNotification) failed")
    }

    fn handle(&self) -> HANDLE {
        self.0.raw()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOutcome {
    Notification,
    Stop,
}

fn wait_or_stop(notification: &MemoryNotification, stop_event: HANDLE) -> Result<WaitOutcome> {
    let result =
        unsafe { WaitForMultipleObjects(&[stop_event, notification.handle()], false, INFINITE) };
    match result.0 {
        value if value == WAIT_OBJECT_0.0 => Ok(WaitOutcome::Stop),
        value if value == WAIT_OBJECT_0.0 + 1 => Ok(WaitOutcome::Notification),
        _ => bail!("WaitForMultipleObjects returned {result:?}"),
    }
}

/// 可取消的低内存监视器。drop 时立即唤醒并 join worker。
pub struct MemoryNotificationMonitor {
    low: Arc<MemoryNotification>,
    stop_event: Arc<OwnedWin32Handle>,
    worker: Option<JoinHandle<()>>,
}

impl MemoryNotificationMonitor {
    pub(crate) fn worker_id(&self) -> Option<thread::ThreadId> {
        self.worker.as_ref().map(|worker| worker.thread().id())
    }

    pub fn start(command_tx: CommandTx) -> Result<Self> {
        Self::start_with(
            command_tx,
            MemoryNotification::create_low()?,
            MemoryNotification::create_high()?,
        )
    }

    fn start_with(
        command_tx: CommandTx,
        low: MemoryNotification,
        high: MemoryNotification,
    ) -> Result<Self> {
        let stop_event = Arc::new(unsafe {
            OwnedWin32Handle::from_raw(
                CreateEventW(None, true, false, None).context("CreateEventW(stop) failed")?,
            )
        });
        let low = Arc::new(low);
        let worker_low = Arc::clone(&low);
        let worker_stop_event = Arc::clone(&stop_event);
        let worker = thread::Builder::new()
            .name("low-memory-monitor".into())
            .spawn(move || {
                if let Err(error) = run(command_tx, worker_stop_event.raw(), &worker_low, high) {
                    crate::log_msg(&format!("[memory-notification] monitor stopped: {error:#}"));
                }
            })
            .context("failed to spawn low-memory monitor")?;

        Ok(Self {
            low,
            stop_event,
            worker: Some(worker),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_pressure_event(command_tx: CommandTx) -> (Self, impl Fn(bool)) {
        use windows::Win32::System::Threading::ResetEvent;

        let event = || unsafe {
            MemoryNotification(OwnedWin32Handle::from_raw(
                CreateEventW(None, true, false, None).unwrap(),
            ))
        };
        let monitor = Self::start_with(command_tx, event(), event()).unwrap();
        let low = Arc::clone(&monitor.low);
        (monitor, move |active| unsafe {
            if active {
                SetEvent(low.handle()).unwrap();
            } else {
                ResetEvent(low.handle()).unwrap();
            }
        })
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// 通知是电平信号；延后执行前先排除已解除的内存压力。
    pub(crate) fn is_low(&self) -> bool {
        unsafe { WaitForSingleObject(self.low.handle(), 0) == WAIT_OBJECT_0 }
    }

    pub(crate) fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            unsafe {
                let _ = SetEvent(self.stop_event.raw());
            }
            let _ = worker.join();
        }
    }
}

impl Drop for MemoryNotificationMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    command_tx: CommandTx,
    stop_event: HANDLE,
    low: &MemoryNotification,
    high: MemoryNotification,
) -> Result<()> {
    let worker = thread::current().id();
    loop {
        // 两种通知之间有中间区间；只有高内存信号才结束本轮压力。
        for (notification, entering) in [(low, true), (&high, false)] {
            if wait_or_stop(notification, stop_event)? == WaitOutcome::Stop {
                return Ok(());
            }
            if command_tx
                .send(TrayCommand::MemoryPressure {
                    worker,
                    low_since: entering.then(Instant::now),
                })
                .is_err()
            {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_low_and_high_memory_notifications() {
        let _low = MemoryNotification::create_low().expect("create low-memory notification");
        let _high = MemoryNotification::create_high().expect("create high-memory notification");
    }

    #[test]
    fn monitor_stops_when_dropped() {
        let (command_tx, _command_rx) = crate::tray::command_channel().expect("command channel");
        let monitor =
            MemoryNotificationMonitor::start(command_tx).expect("start low-memory monitor");
        drop(monitor);
    }
}
