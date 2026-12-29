use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use gpui_kit::{Keystroke, OperatingSystem};
use smol::channel::Sender;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    WM_HOTKEY, WM_QUIT,
};

use crate::settings::Settings;
use crate::tray::TrayCommand;

const HOTKEY_ID_OPTIMIZE: i32 = 1;
const SHUTDOWN_TIMEOUT_MS: u32 = 1_000;

static COMMAND_TX: OnceLock<Sender<TrayCommand>> = OnceLock::new();
static SERVICE: Mutex<HotkeyService> = Mutex::new(HotkeyService { worker: None });

/// 解析后的全局热键组合，供 `RegisterHotKey` 使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub modifiers: HOT_KEY_MODIFIERS,
    pub virtual_key: VIRTUAL_KEY,
}

impl HotkeyBinding {
    pub const DEFAULT_CLEANUP: &'static str = "Ctrl+Alt+C";

    pub fn parse(chord: &str) -> Option<Self> {
        let chord = chord.trim();
        if chord.is_empty() {
            return None;
        }

        let parts: Vec<&str> = chord
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() < 2 {
            return None;
        }

        let (modifiers, key) = parts.split_at(parts.len() - 1);
        let mut flags = HOT_KEY_MODIFIERS(0);
        for modifier in modifiers {
            match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => flags |= MOD_CONTROL,
                "alt" => flags |= MOD_ALT,
                "shift" => flags |= MOD_SHIFT,
                "win" | "windows" => flags |= MOD_WIN,
                _ => return None,
            }
        }

        if flags == HOT_KEY_MODIFIERS(0) {
            return None;
        }

        let virtual_key = parse_virtual_key(key[0])?;
        Some(Self {
            modifiers: flags | MOD_NOREPEAT,
            virtual_key,
        })
    }

    /// 由修饰键标志与主键 token 生成设置用组合，如 `Ctrl+Alt+C`。
    pub fn format_chord(
        control: bool,
        alt: bool,
        shift: bool,
        win: bool,
        key: &str,
    ) -> Option<String> {
        if is_modifier_key(key) {
            return None;
        }
        let key = normalize_key_token(key)?;
        if !control && !alt && !shift && !win {
            return None;
        }

        let mut parts = Vec::<String>::new();
        if control {
            parts.push("Ctrl".into());
        }
        if alt {
            parts.push("Alt".into());
        }
        if shift {
            parts.push("Shift".into());
        }
        if win {
            parts.push("Win".into());
        }
        parts.push(key.to_string());
        let chord = parts.join("+");
        Self::parse(&chord).map(|_| chord)
    }

    /// 将设置用组合（如 `Ctrl+Alt+C`）转为 GPUI `Keystroke`，供 `Kbd` 显示。
    pub fn chord_to_keystroke(chord: &str) -> Option<Keystroke> {
        let chord = chord.trim();
        if chord.is_empty() {
            return None;
        }

        let parts: Vec<&str> = chord
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() < 2 {
            return None;
        }

        let (modifiers, key) = parts.split_at(parts.len() - 1);
        let mut tokens = Vec::<String>::new();
        for modifier in modifiers {
            let token = match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => "ctrl",
                "alt" => "alt",
                "shift" => "shift",
                "win" | "windows" => "win",
                _ => return None,
            };
            tokens.push(token.into());
        }

        let key = key[0].trim().to_ascii_lowercase();
        if key.len() != 1 {
            return None;
        }
        tokens.push(key);
        Keystroke::parse_with_os(&tokens.join("-"), OperatingSystem::Windows).ok()
    }
}

fn is_modifier_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "shift"
            | "alt"
            | "control"
            | "ctrl"
            | "win"
            | "windows"
            | "super"
            | "cmd"
            | "meta"
            | "fn"
            | "capslock"
            | "caps lock"
    )
}

fn normalize_key_token(key: &str) -> Option<char> {
    let key = key.trim();
    if key.len() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphanumeric() {
            return Some(ch.to_ascii_uppercase());
        }
    }
    None
}

fn parse_virtual_key(key: &str) -> Option<VIRTUAL_KEY> {
    Some(VIRTUAL_KEY(normalize_key_token(key)? as u16))
}

struct StopEvent {
    handle: OwnedHandle,
    requested: AtomicBool,
}

impl StopEvent {
    fn new() -> Result<Self> {
        let event = unsafe { CreateEventW(None, true, false, None) }
            .context("failed to create hotkey stop event")?;
        Ok(Self {
            // CreateEventW 成功后返回的新句柄由 OwnedHandle 唯一持有。
            handle: unsafe { OwnedHandle::from_raw_handle(event.0) },
            requested: AtomicBool::new(false),
        })
    }

    fn signal(&self) -> Result<()> {
        // 即使唤醒失败，下一条热键消息也只能使线程退出，不能触发清理。
        self.requested.store(true, Ordering::Release);
        unsafe { SetEvent(HANDLE(self.handle.as_raw_handle())) }
            .context("failed to signal hotkey stop event")
    }
}

struct HotkeyWorker {
    binding: HotkeyBinding,
    stop: Arc<StopEvent>,
    thread: JoinHandle<()>,
}

impl Drop for HotkeyWorker {
    fn drop(&mut self) {
        // 超时后由监听线程继续持有事件，避免关闭仍在等待中的句柄。
        if let Err(error) = self
            .stop
            .signal()
            .and_then(|()| wait_for_exit(&self.thread))
        {
            crate::log_msg(&format!("[hotkey] shutdown failed: {error:#}"));
        }
    }
}

fn wait_for_exit(thread: &JoinHandle<()>) -> Result<()> {
    let handle = HANDLE(thread.as_raw_handle());
    match unsafe { WaitForSingleObject(handle, SHUTDOWN_TIMEOUT_MS) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => bail!("hotkey listener shutdown timed out"),
        _ => Err(std::io::Error::last_os_error()).context("failed to wait for hotkey listener"),
    }
}

struct HotkeyService {
    worker: Option<HotkeyWorker>,
}

impl HotkeyService {
    fn apply(&mut self, settings: &Settings) -> Result<()> {
        if !settings.cleanup_hotkey_enabled {
            self.worker = None;
            crate::log_msg("[hotkey] disabled");
            return Ok(());
        }

        let binding =
            HotkeyBinding::parse(&settings.cleanup_hotkey).context("invalid hotkey chord")?;
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.binding == binding)
        {
            return Ok(());
        }

        let worker = spawn_hotkey_worker(binding)?;
        self.worker = Some(worker);
        crate::log_msg(&format!("[hotkey] registered {}", settings.cleanup_hotkey));
        Ok(())
    }
}

fn spawn_hotkey_worker(binding: HotkeyBinding) -> Result<HotkeyWorker> {
    let stop = Arc::new(StopEvent::new()?);
    let worker_stop = Arc::clone(&stop);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);

    let thread = std::thread::Builder::new()
        .name("hotkey-listener".into())
        .spawn(move || {
            // 不指定窗口时，WM_HOTKEY 直接投递到注册线程的队列。
            let registration = unsafe {
                RegisterHotKey(
                    None,
                    HOTKEY_ID_OPTIMIZE,
                    binding.modifiers,
                    u32::from(binding.virtual_key.0),
                )
            };
            if let Err(error) = registration {
                let _ = ready_tx.send(Err(error));
                return;
            }

            if ready_tx.send(Ok(())).is_ok()
                && let Err(error) = message_loop(&worker_stop)
            {
                crate::log_msg(&format!("[hotkey] listener failed: {error:#}"));
            }
            if let Err(error) = unsafe { UnregisterHotKey(None, HOTKEY_ID_OPTIMIZE) } {
                crate::log_msg(&format!("[hotkey] unregister failed: {error}"));
            }
        })
        .context("failed to spawn hotkey listener thread")?;

    ready_rx
        .recv()
        .context("hotkey listener exited before registration completed")?
        .context("RegisterHotKey failed")?;

    Ok(HotkeyWorker {
        binding,
        stop,
        thread,
    })
}

pub fn bind_command_sender(tx: Sender<TrayCommand>) {
    let _ = COMMAND_TX.set(tx);
}

pub fn sync(settings: &Settings) -> Result<()> {
    if settings.cleanup_hotkey_enabled && COMMAND_TX.get().is_none() {
        bail!("hotkey command channel unavailable");
    }

    SERVICE
        .lock()
        .map_err(|_| anyhow::anyhow!("hotkey service mutex poisoned"))?
        .apply(settings)
}

fn message_loop(stop: &StopEvent) -> Result<()> {
    let handles = [HANDLE(stop.handle.as_raw_handle())];
    let mut msg = MSG::default();
    loop {
        // 停止事件排在消息之前。每次只取一条，防止消息持续涌入时饿死停止请求。
        let wake = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wake == WAIT_OBJECT_0 || stop.requested.load(Ordering::Acquire) {
            return Ok(());
        }
        if wake.0 != WAIT_OBJECT_0.0 + 1 {
            return Err(std::io::Error::last_os_error()).context("hotkey message wait failed");
        }

        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            continue;
        }
        if stop.requested.load(Ordering::Acquire) || msg.message == WM_QUIT {
            return Ok(());
        }
        if msg.message == WM_HOTKEY
            && msg.wParam.0 == HOTKEY_ID_OPTIMIZE as usize
            && let Some(tx) = COMMAND_TX.get()
        {
            let _ = tx.try_send(TrayCommand::Optimize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_wakes_an_idle_listener() {
        let stop = Arc::new(StopEvent::new().unwrap());
        let worker_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
        let thread = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            message_loop(&worker_stop).unwrap();
        });

        ready_rx.recv().unwrap();
        stop.signal().unwrap();
        wait_for_exit(&thread).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn shutdown_precedes_pending_messages() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, PostThreadMessageW, WM_APP};

        // 使用独立线程队列，不注册或合成任何系统热键。
        let thread = std::thread::spawn(|| {
            let stop = StopEvent::new().unwrap();
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                PostThreadMessageW(GetCurrentThreadId(), WM_APP, WPARAM(0), LPARAM(0)).unwrap();
            }
            stop.signal().unwrap();
            message_loop(&stop).unwrap();
            assert!(unsafe { PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_REMOVE) }.as_bool());
        });
        wait_for_exit(&thread).unwrap();
        thread.join().unwrap();
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn rebinding_preserves_old_registration_on_collision_and_skips_equivalent_chords() {
        let candidates = || {
            ('0'..='9').chain('A'..='Z').map(|key| Settings {
                cleanup_hotkey_enabled: true,
                cleanup_hotkey: format!("Ctrl+Alt+Shift+{key}"),
                ..Default::default()
            })
        };
        let mut service = HotkeyService { worker: None };
        let original = candidates()
            .find(|settings| service.apply(settings).is_ok())
            .expect("an uncommon hotkey must be available for the test");
        let original_binding = HotkeyBinding::parse(&original.cleanup_hotkey).unwrap();

        // 单独的 RAII worker 在整个测试期间占用冲突组合。
        // 两个 worker 均不绑定 COMMAND_TX，也不合成热键/清理命令。
        let (conflicting, _reservation) = candidates()
            .find_map(|settings| {
                let binding = HotkeyBinding::parse(&settings.cleanup_hotkey).unwrap();
                spawn_hotkey_worker(binding)
                    .ok()
                    .map(|worker| (settings, worker))
            })
            .expect("a second uncommon hotkey must be available for the test");

        assert!(service.apply(&conflicting).is_err());
        assert!(
            spawn_hotkey_worker(original_binding).is_err(),
            "the original chord must remain registered after a collision"
        );

        let mut equivalent = original.clone();
        equivalent.cleanup_hotkey = format!(
            "shift + ALT + control + {}",
            original
                .cleanup_hotkey
                .rsplit('+')
                .next()
                .unwrap()
                .to_ascii_lowercase()
        );
        service
            .apply(&equivalent)
            .expect("an equivalent binding must be a no-op");

        equivalent.cleanup_hotkey = "invalid".into();
        assert!(service.apply(&equivalent).is_err());
        assert!(
            spawn_hotkey_worker(original_binding).is_err(),
            "invalid settings must not unregister the original chord"
        );

        equivalent.cleanup_hotkey_enabled = false;
        service.apply(&equivalent).expect("disabling must succeed");
        let _released = spawn_hotkey_worker(original_binding)
            .expect("disabling must release the original chord");
    }

    #[test]
    fn chord_to_keystroke_parses_settings_chords() {
        let keystroke = HotkeyBinding::chord_to_keystroke("Alt+Shift+C").expect("valid keystroke");
        assert!(keystroke.modifiers.alt);
        assert!(keystroke.modifiers.shift);
        assert_eq!(keystroke.key, "c");

        assert!(HotkeyBinding::chord_to_keystroke("Ctrl+5").is_some());
        assert!(HotkeyBinding::chord_to_keystroke("invalid").is_none());
    }

    #[test]
    fn format_chord_builds_register_hotkey_compatible_chords() {
        let chord =
            HotkeyBinding::format_chord(false, true, true, false, "c").expect("valid chord");
        assert_eq!(chord, "Alt+Shift+C");
        assert!(HotkeyBinding::parse(&chord).is_some());
    }

    #[test]
    fn format_chord_rejects_modifier_only_and_unmodified_keys() {
        assert!(HotkeyBinding::format_chord(false, true, false, false, "shift").is_none());
        assert!(HotkeyBinding::format_chord(false, false, false, false, "c").is_none());
    }

    #[test]
    fn parse_default_cleanup_hotkey() {
        let binding = HotkeyBinding::parse("Ctrl+Alt+C").expect("valid chord");
        assert_eq!(binding.modifiers, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);
        assert_eq!(binding.virtual_key, VIRTUAL_KEY(b'C' as u16));
    }

    #[test]
    fn parse_rejects_empty_and_modifier_only_chords() {
        assert!(HotkeyBinding::parse("").is_none());
        assert!(HotkeyBinding::parse("Ctrl+Shift").is_none());
        assert!(HotkeyBinding::parse("M").is_none());
    }

    #[test]
    fn parse_supports_alt_and_win_modifiers() {
        let binding = HotkeyBinding::parse("Ctrl+Alt+O").expect("valid chord");
        assert_eq!(binding.modifiers, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT);
        assert_eq!(binding.virtual_key, VIRTUAL_KEY(b'O' as u16));

        let binding = HotkeyBinding::parse("Win+Shift+C").expect("valid chord");
        assert_eq!(binding.modifiers, MOD_WIN | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(binding.virtual_key, VIRTUAL_KEY(b'C' as u16));
    }
}
