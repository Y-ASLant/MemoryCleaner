//! 任务栏信息窗口。
//!
//! 优先 `SetParent` 嵌进 `Shell_TrayWnd`；失败再 `TOPMOST`。
//! 绘制：GDI 光栅化到位图，`UpdateLayeredWindow` 原子提交整帧。
//! 不用 DirectComposition 合成交换链：那条路径要等 `Present` 翻转，被任务栏重绘打断时会露出半帧。
//! 窗口由主线程管理；只有 UIA 探测在专用 MTA 线程运行。

mod widgets;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, FARPROC, FreeLibrary, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, AddFontMemResourceEx, BI_RGB, BITMAPINFO,
    BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_NORMAL,
    GdiFlush, GetDC, GetDeviceCaps, GetTextExtentPoint32W, GetTextMetricsW, HBITMAP, HDC, HFONT,
    HGDIOBJ, HMONITOR, LOGPIXELSY, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, OUT_DEFAULT_PRECIS,
    ReleaseDC, ScreenToClient, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
    TextOutW,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
    MONITOR_DPI_TYPE, PROCESS_DPI_AWARENESS, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowExW, FindWindowW, GA_PARENT,
    GetAncestor, GetWindowRect, HMENU, HWND_TOPMOST, IDC_ARROW, LoadCursorW, RegisterClassW,
    SW_SHOWNOACTIVATE, SWP_DEFERERASE, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOREDRAW,
    SWP_NOSENDCHANGING, SWP_NOZORDER, SetParent, SetProcessDPIAware, SetWindowPos, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP, WM_NCDESTROY,
    WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSW, WS_CLIPSIBLINGS, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR, s, w};

use crate::memory::MemorySection;
use crate::system_metrics::CpuNetworkSnapshot;

use crate::win32::wide_null;

const CLASS_NAME: PCWSTR = w!("MemoryCleanerLite.TaskbarWindow");
const PAD_X: i32 = 4;
const PAD_Y: i32 = 2;
const COL_GAP: i32 = 10;
const LINE_GAP: i32 = 0;
const GAP_FROM_NOTIFY: i32 = 2;
/// 几何抖动阈值：过大时会盖住通知区/天气板边缘。
const GEOMETRY_SLACK_PX: u32 = 2;
const THEME_RECHECK: Duration = Duration::from_secs(5);
/// 固定尺寸时，文字更新不触发 FindWindow/UIA。
const GEOMETRY_RECHECK: Duration = Duration::from_secs(2);
// 仅指标条使用：Lilex 2.601 子集保留可打印 ASCII、破折号和上下箭头。
const FONT_TTF: &[u8] = include_bytes!("../fonts/Lilex-Regular.ttf");
const FONT_FACE: &str = "Lilex";
/// 测试用默认磅值（与 settings::TASKBAR_FONT_PT_DEFAULT 一致）。
#[cfg(test)]
const DEFAULT_FONT_POINT_SIZE: i32 = 10;
/// 列宽上限样例，避免网速/百分比位数变化改窗宽。
const SLOT_UP: &str = "↑: 999.99 MB/s";
const SLOT_DOWN: &str = "↓: 999.99 MB/s";
const SLOT_CPU: &str = "CPU: 100%";
const SLOT_RAM: &str = "RAM: 100%";

thread_local! {
    // DestroyWindow 可同步重入窗口过程。句柄只在这里持有，销毁时立即失效，
    // 不借用 STATE，也不靠 IsWindow 判断已复用的 HWND。
    static SURFACE: Cell<Option<HWND>> = const { Cell::new(None) };
    static STATE: RefCell<Option<TaskbarWindowState>> = const { RefCell::new(None) };
}

static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();
static FONT_LOADED: OnceLock<bool> = OnceLock::new();

struct TaskbarWindowState {
    taskbar: Option<HWND>,
    widgets: widgets::Widgets,
    enabled: bool,
    /// 已 SetParent 到任务栏（TM 路径）。
    embedded: bool,
    up: String,
    down: String,
    cpu: String,
    ram: String,
    // 保留测量尺寸；任务栏暂时变窄时只裁剪实际表面。
    width: i32,
    height: i32,
    surface_size: (i32, i32),
    pos_x: i32,
    pos_y: i32,
    font: HFONT,
    /// 逻辑磅值（与 settings 一致，已钳位）。
    font_point_size: i32,
    dpi: i32,
    /// `true` = 白字（深色栏）；`false` = 黑字（浅色栏）
    light_text: bool,
    /// 主题缓存时刻，避免每秒读主题抖动导致反色闪。
    theme_checked_at: Instant,
    /// 上次几何复查，独立于文字刷新。
    geom_checked_at: Instant,
}

fn cell_up(up: &str) -> String {
    format!("↑: {up}")
}
fn cell_down(down: &str) -> String {
    format!("↓: {down}")
}
fn cell_cpu(cpu: &str) -> String {
    format!("CPU: {cpu}")
}
fn cell_ram(ram: &str) -> String {
    format!("RAM: {ram}")
}

pub fn install(font_point_size: u32, enabled: bool) -> anyhow::Result<()> {
    let taskbar = find_taskbar();
    let mut state = new_state(font_point_size, taskbar)?;
    state.enabled = enabled;
    shutdown();
    relocate_and_paint(&mut state, taskbar, true);
    STATE.set(Some(state));
    Ok(())
}

fn new_state(font_point_size: u32, taskbar: Option<HWND>) -> anyhow::Result<TaskbarWindowState> {
    ensure_class()?;
    let font_point_size = crate::settings::normalize_font_point_size(font_point_size) as i32;
    let dpi = window_dpi(taskbar.unwrap_or_default());
    let font = create_font(dpi, font_point_size)?;
    let up = cell_up("—");
    let down = cell_down("—");
    let cpu = cell_cpu("—");
    let ram = cell_ram("—");
    let (width, height) = measure_grid(font, &up, &down, &cpu, &ram).inspect_err(|_| unsafe {
        let _ = DeleteObject(font.into());
    })?;
    Ok(TaskbarWindowState {
        taskbar: None,
        widgets: widgets::Widgets::default(),
        enabled: true,
        embedded: false,
        up,
        down,
        cpu,
        ram,
        width,
        height,
        surface_size: (0, 0),
        pos_x: i32::MIN,
        pos_y: i32::MIN,
        font,
        font_point_size,
        dpi,
        light_text: !system_uses_light_theme().unwrap_or(false),
        theme_checked_at: Instant::now(),
        geom_checked_at: Instant::now(),
    })
}

fn create_surface(width: i32, height: i32) -> windows::core::Result<HWND> {
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            CLASS_NAME,
            PCWSTR::null(),
            WS_POPUP | WS_CLIPSIBLINGS,
            0,
            0,
            width,
            height,
            None,
            None::<HMENU>,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )
    }
}

fn destroy_surface() {
    if let Some(hwnd) = SURFACE.get() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

pub fn set_enabled(enabled: bool) {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.enabled == enabled {
            return;
        }
        state.enabled = enabled;
        if enabled {
            state.geom_checked_at = Instant::now();
            relocate_and_paint(state, find_taskbar(), true);
        } else {
            state.widgets.invalidate();
            destroy_surface();
        }
    });
}

fn replace_font(state: &mut TaskbarWindowState, dpi: i32, point_size: i32) -> bool {
    let Ok(font) = create_font(dpi, point_size) else {
        return false;
    };
    let Ok((width, height)) = measure_grid(font, &state.up, &state.down, &state.cpu, &state.ram)
    else {
        unsafe {
            let _ = DeleteObject(font.into());
        }
        return false;
    };
    unsafe {
        let _ = DeleteObject(state.font.into());
    }
    state.font = font;
    state.font_point_size = point_size;
    state.dpi = dpi;
    state.width = width;
    state.height = height;
    true
}

/// 更新任务栏字体磅值（settings.toml）；与当前相同则 noop。
pub fn set_font_point_size(font_point_size: u32) {
    let font_point_size = crate::settings::normalize_font_point_size(font_point_size) as i32;
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.font_point_size != font_point_size
            && replace_font(state, state.dpi, font_point_size)
            && state.enabled
            && SURFACE.get().is_some()
        {
            relocate_and_paint(state, find_taskbar(), true);
        }
    });
}

pub fn update(physical: &MemorySection, cpu_network: &CpuNetworkSnapshot) {
    STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if !state.enabled {
            return;
        }

        let old_size = (state.width, state.height);
        let due = state.widgets.poll() || geometry_due(state.geom_checked_at.elapsed());

        let up = cell_up(&cpu_network.upload_label());
        let down = cell_down(&cpu_network.download_label());
        let cpu = cell_cpu(&cpu_network.cpu_label());
        let ram = cell_ram(&physical.percent_label());

        let mut theme_changed = false;
        if state.theme_checked_at.elapsed() >= THEME_RECHECK {
            state.theme_checked_at = Instant::now();
            // 读不到主题注册表时保持当前字色。
            if let Some(light) = system_uses_light_theme() {
                let light_text = !light;
                if state.light_text != light_text {
                    state.light_text = light_text;
                    theme_changed = true;
                }
            }
        }

        let text_changed =
            state.up != up || state.down != down || state.cpu != cpu || state.ram != ram;
        if text_changed {
            state.up = up;
            state.down = down;
            state.cpu = cpu;
            state.ram = ram;
            if let Ok((w, h)) =
                measure_grid(state.font, &state.up, &state.down, &state.cpu, &state.ram)
            {
                // 1px 测量抖动会 SetWindowPos，偶发闪一下。
                if state.pos_x == i32::MIN
                    || (state.width - w).abs() > 2
                    || (state.height - h).abs() > 2
                {
                    state.width = w;
                    state.height = h;
                }
            }
        }

        let content_changed = text_changed || theme_changed;
        if due {
            state.geom_checked_at = Instant::now();
            relocate_and_paint(state, find_taskbar(), content_changed);
        } else if let Some(hwnd) = SURFACE.get() {
            if old_size != (state.width, state.height) {
                relocate_and_paint(state, find_taskbar(), true);
            } else if content_changed && !present_layered(state, hwnd) {
                destroy_surface();
            }
        }
    });
}

pub fn shutdown() {
    let state = STATE.take();
    destroy_surface();
    if let Some(state) = state {
        unsafe {
            let _ = DeleteObject(state.font.into());
        }
    }
}

fn geometry_due(elapsed: Duration) -> bool {
    elapsed >= GEOMETRY_RECHECK
}

fn position_changed(previous: i32, current: i32) -> bool {
    previous.abs_diff(current) > GEOMETRY_SLACK_PX
}

fn relocate_and_paint(
    state: &mut TaskbarWindowState,
    taskbar: Option<HWND>,
    content_changed: bool,
) {
    if !state.enabled {
        return;
    }
    let Some(taskbar) = taskbar else {
        destroy_surface();
        state.taskbar = None;
        state.widgets.invalidate();
        return;
    };
    if state.taskbar != Some(taskbar) {
        destroy_surface();
        state.taskbar = Some(taskbar);
    }
    if let Some(hwnd) = SURFACE.get()
        && state.embedded
        && unsafe { GetAncestor(hwnd, GA_PARENT) } != taskbar
    {
        destroy_surface();
    }
    let fresh = SURFACE.get().is_none();
    if fresh {
        state.widgets.invalidate();
    }
    // 包括停用期间移动任务栏、Explorer 重启等不经过常规定时刷新的路径。
    let dpi = window_dpi(taskbar);
    let font_changed = dpi != state.dpi && replace_font(state, dpi, state.font_point_size);
    let Some((screen_x, screen_y, width, height)) =
        compute_screen_placement(taskbar, state.width, state.height, dpi, &mut state.widgets)
    else {
        state.widgets.invalidate();
        destroy_surface();
        return;
    };
    let hwnd = if let Some(hwnd) = SURFACE.get() {
        hwnd
    } else {
        let Ok(hwnd) = create_surface(width, height) else {
            return;
        };
        SURFACE.set(Some(hwnd));
        // SetParent 返回旧父窗口，原来无父窗口时 NULL 也可能成功。
        unsafe {
            let _ = SetParent(hwnd, Some(taskbar));
            if SURFACE.get() != Some(hwnd) {
                return;
            }
            state.embedded = GetAncestor(hwnd, GA_PARENT) == taskbar;
            if !state.embedded && GetWindowRect(taskbar, &mut RECT::default()).is_err() {
                destroy_surface();
                return;
            }
        }
        hwnd
    };

    let geometry_changed = fresh
        || position_changed(state.pos_x, screen_x)
        || position_changed(state.pos_y, screen_y)
        || state.surface_size != (width, height);

    if !geometry_changed && !content_changed && !font_changed {
        return;
    }

    if geometry_changed {
        let (x, y, insert_after, flags) = if state.embedded {
            let mut pt = POINT {
                x: screen_x,
                y: screen_y,
            };
            if !unsafe { ScreenToClient(taskbar, &mut pt) }.as_bool() {
                destroy_surface();
                return;
            }
            (
                pt.x,
                pt.y,
                None,
                SWP_NOACTIVATE
                    | SWP_NOZORDER
                    | SWP_NOREDRAW
                    | SWP_NOCOPYBITS
                    | SWP_DEFERERASE
                    | SWP_NOSENDCHANGING,
            )
        } else {
            (
                screen_x,
                screen_y,
                Some(HWND_TOPMOST),
                SWP_NOACTIVATE
                    | SWP_NOREDRAW
                    | SWP_NOCOPYBITS
                    | SWP_DEFERERASE
                    | SWP_NOSENDCHANGING,
            )
        };

        if SURFACE.get() != Some(hwnd)
            || unsafe { SetWindowPos(hwnd, insert_after, x, y, width, height, flags) }.is_err()
        {
            destroy_surface();
            return;
        }
        state.pos_x = screen_x;
        state.pos_y = screen_y;
        state.surface_size = (width, height);
    }

    if !present_layered(state, hwnd) {
        destroy_surface();
    } else if fresh && SURFACE.get() == Some(hwnd) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

/// 屏幕坐标：贴通知区左侧，并避让右侧天气/小组件板。
fn compute_screen_placement(
    taskbar: HWND,
    width: i32,
    height: i32,
    dpi: i32,
    widgets: &mut widgets::Widgets,
) -> Option<(i32, i32, i32, i32)> {
    let mut bar = RECT::default();
    unsafe { GetWindowRect(taskbar, &mut bar) }.ok()?;
    if bar.right <= bar.left || bar.bottom <= bar.top {
        return None;
    }
    let notify = find_notify(taskbar).and_then(|hwnd| {
        let mut nr = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut nr) }.ok()?;
        Some(nr)
    });
    let widgets_left =
        if bar.right - bar.left >= bar.bottom - bar.top && taskbar_widgets_btn_shown() {
            widgets.left(taskbar, bar, notify.map_or(bar.right, |nr| nr.left), dpi)
        } else {
            widgets.invalidate();
            None
        };
    Some(place_strip(bar, notify, widgets_left, width, height))
}

fn place_strip(
    bar: RECT,
    notify: Option<RECT>,
    widgets_left: Option<i32>,
    width: i32,
    height: i32,
) -> (i32, i32, i32, i32) {
    let bar_w = bar.right - bar.left;
    let bar_h = bar.bottom - bar.top;
    let height = height.min(bar_h);
    let width = width.min(bar_w);

    let (mut x, mut y) = if bar_w >= bar_h {
        let right_limit = bar
            .right
            .min(notify.map_or(bar.right, |nr| nr.left))
            .min(widgets_left.unwrap_or(bar.right));
        let x = (right_limit - width - GAP_FROM_NOTIFY).max(bar.left + GAP_FROM_NOTIFY);
        let y = bar.top + (bar_h - height).max(0) / 2;
        (x, y)
    } else if let Some(nr) = notify {
        let x = bar.left + (bar_w - width).max(0) / 2;
        let y = (nr.top - height - GAP_FROM_NOTIFY).max(bar.top + GAP_FROM_NOTIFY);
        (x, y)
    } else {
        (
            bar.left + (bar_w - width).max(0) / 2,
            bar.bottom - height - GAP_FROM_NOTIFY,
        )
    };

    x = x.clamp(bar.left, (bar.right - width).max(bar.left));
    y = y.clamp(bar.top, (bar.bottom - height).max(bar.top));
    (x, y, width, height)
}

fn taskbar_widgets_btn_shown() -> bool {
    hkcu_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        "TaskbarDa",
    )
    .is_some_and(|v| v != 0)
}

fn ensure_font_loaded() {
    let _ = FONT_LOADED.get_or_init(|| {
        let mut fonts_added = 0u32;
        let ok = unsafe {
            let handle = AddFontMemResourceEx(
                FONT_TTF.as_ptr() as *const _,
                FONT_TTF.len() as u32,
                None,
                &raw mut fonts_added,
            );
            !handle.is_invalid()
        };
        if !ok && let Some(path) = font_disk_path() {
            let wide = wide_null(&path);
            unsafe {
                windows::Win32::Graphics::Gdi::AddFontResourceExW(
                    PCWSTR(wide.as_ptr()),
                    windows::Win32::Graphics::Gdi::FR_PRIVATE,
                    None,
                );
            }
        }
        true
    });
}

fn font_disk_path() -> Option<String> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("fonts").join("Lilex-Regular.ttf"));
        candidates.push(dir.join("Lilex-Regular.ttf"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/fonts/Lilex-Regular.ttf"));
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

fn ensure_class() -> anyhow::Result<()> {
    if CLASS_REGISTERED.get().is_some() {
        return Ok(());
    }
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        let err = windows::core::Error::from_thread();
        if err.code() != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(anyhow::anyhow!("RegisterClassW failed: {err}"));
        }
    }
    let _ = CLASS_REGISTERED.set(());
    Ok(())
}

fn find_taskbar() -> Option<HWND> {
    unsafe { FindWindowW(w!("Shell_TrayWnd"), None).ok() }
}

fn find_notify(taskbar: HWND) -> Option<HWND> {
    unsafe { FindWindowExW(Some(taskbar), None, w!("TrayNotifyWnd"), None).ok() }
}

// Windows 8 没有以下 8.1/10 导出，不能让加载器静态绑定这些符号。
fn user32_proc(name: PCSTR) -> FARPROC {
    // 本程序静态链接 user32，函数指针在整个进程中有效。
    let user32 = unsafe { GetModuleHandleW(w!("user32.dll")) }.ok()?;
    unsafe { GetProcAddress(user32, name) }
}

type RawProc = unsafe extern "system" fn() -> isize;
type SetAwareness = unsafe extern "system" fn(PROCESS_DPI_AWARENESS) -> HRESULT;
type MonitorDpi =
    unsafe extern "system" fn(HMONITOR, MONITOR_DPI_TYPE, *mut u32, *mut u32) -> HRESULT;

struct ShcoreDpi {
    set_awareness: SetAwareness,
    monitor_dpi: MonitorDpi,
}

static SHCORE_DPI: LazyLock<Option<ShcoreDpi>> = LazyLock::new(|| {
    let module =
        unsafe { LoadLibraryExW(w!("shcore.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
    let set = unsafe { GetProcAddress(module, s!("SetProcessDpiAwareness")) };
    let get = unsafe { GetProcAddress(module, s!("GetDpiForMonitor")) };
    let (Some(set), Some(get)) = (set, get) else {
        unsafe {
            let _ = FreeLibrary(module);
        }
        return None;
    };
    // 签名对应上述两个 SDK 导出；保留一次模块引用，生命周期与缓存相同。
    Some(ShcoreDpi {
        set_awareness: unsafe { std::mem::transmute::<RawProc, SetAwareness>(set) },
        monitor_dpi: unsafe { std::mem::transmute::<RawProc, MonitorDpi>(get) },
    })
});

/// 须在首个窗口创建前设置，使窗口定位、GetWindowRect 和 UIA 都使用物理屏幕坐标。
pub fn init_process_dpi_awareness() {
    if let Some(proc) = user32_proc(s!("SetProcessDpiAwarenessContext")) {
        let set: unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> BOOL =
            unsafe { std::mem::transmute(proc) };
        if unsafe { set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.as_bool() {
            return;
        }
    }
    if let Some(api) = SHCORE_DPI.as_ref()
        && unsafe { (api.set_awareness)(PROCESS_PER_MONITOR_DPI_AWARE) }.is_ok()
    {
        return;
    }
    // Windows 8 只支持系统 DPI。
    unsafe {
        let _ = SetProcessDPIAware();
    }
}

fn window_dpi(hwnd: HWND) -> i32 {
    type WindowDpi = unsafe extern "system" fn(HWND) -> u32;
    static GET: LazyLock<Option<WindowDpi>> = LazyLock::new(|| {
        let proc = user32_proc(s!("GetDpiForWindow"))?;
        Some(unsafe { std::mem::transmute::<RawProc, WindowDpi>(proc) })
    });
    if !hwnd.is_invalid() {
        if let Some(get) = *GET {
            let dpi = unsafe { get(hwnd) };
            if dpi != 0 {
                return dpi as i32;
            }
        } else if let Some(api) = SHCORE_DPI.as_ref() {
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let (mut x, mut y) = (0, 0);
            if unsafe { (api.monitor_dpi)(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok()
                && y != 0
            {
                return y as i32;
            }
        }
    }
    unsafe {
        let hdc = GetDC(Some(hwnd));
        if hdc.is_invalid() {
            return 96;
        }
        let dpi = GetDeviceCaps(Some(hdc), LOGPIXELSY);
        let _ = ReleaseDC(Some(hwnd), hdc);
        if dpi > 0 { dpi } else { 96 }
    }
}

/// 浅色任务栏主题（黑字）。只信注册表；不采屏幕（BitBlt 会触发 DWM 重合成）。
fn system_uses_light_theme() -> Option<bool> {
    Some(
        hkcu_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "SystemUsesLightTheme",
        )? != 0,
    )
}

fn hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey = wide_null(subkey);
    let mut key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
    }
    .is_err()
    {
        return None;
    }
    let key = unsafe { crate::win32::handle::OwnedRegistryKey::from_raw(key) };
    let name = wide_null(value_name);
    let mut data = [0u8; 4];
    let mut data_size = data.len() as u32;
    let mut ty = REG_DWORD;
    if unsafe {
        RegQueryValueExW(
            key.raw(),
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut ty),
            Some(data.as_mut_ptr()),
            Some(&mut data_size),
        )
    }
    .is_err()
        || ty != REG_DWORD
        || data_size < 4
    {
        return None;
    }
    Some(u32::from_le_bytes(data))
}

/// MSDN：`lfHeight = -MulDiv(pt, dpi, 72)`（就近取整）。
fn font_height_px(dpi: i32, point_size: i32) -> i32 {
    let pt = point_size.max(1) as i64;
    let dpi = dpi.max(1) as i64;
    // MulDiv 对正数就近取整：+(c/2) 再除。
    let h = -((pt * dpi + 36) / 72) as i32;
    if h == 0 { -1 } else { h }
}

fn create_font(dpi: i32, point_size: i32) -> anyhow::Result<HFONT> {
    ensure_font_loaded();
    let height = font_height_px(dpi, point_size);
    let face = wide_null(FONT_FACE);
    let font = unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    };
    if font.is_invalid() {
        anyhow::bail!("CreateFontW failed");
    }
    Ok(font)
}

/// 两行排版。行距用 ascent。按可见字面（字顶到次行基线）居中，空的下行不把字顶上去。
struct Rows {
    height: i32,
    y0: i32,
    y1: i32,
}

fn rows(hdc: HDC) -> Rows {
    let mut tm = TEXTMETRICW::default();
    unsafe {
        let _ = GetTextMetricsW(hdc, &mut tm);
    }
    let cell = tm.tmHeight.max(1);
    let ascent = tm.tmAscent.clamp(1, cell);
    let internal = tm.tmInternalLeading.clamp(0, ascent);
    let descent = tm.tmDescent.max(0);
    let step = ascent + LINE_GAP;
    let body = ascent - internal;
    let visible = step + body;
    let pad = PAD_Y.max(descent);
    let height = visible + pad * 2;
    // 实测字墨质心比窗口中线高 2px（↓ 下行把外接框拉低）。下移后对齐任务栏时钟。
    let y0 = pad - internal + 2;
    Rows {
        height,
        y0,
        y1: y0 + step,
    }
}

fn measure_grid(
    font: HFONT,
    up: &str,
    down: &str,
    cpu: &str,
    ram: &str,
) -> anyhow::Result<(i32, i32)> {
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            anyhow::bail!("GetDC failed");
        }
        let old = SelectObject(screen, font.into());
        let (w_up, _) = text_extent(screen, up);
        let (w_down, _) = text_extent(screen, down);
        let (w_cpu, _) = text_extent(screen, cpu);
        let (w_ram, _) = text_extent(screen, ram);
        let (w_up_slot, _) = text_extent(screen, SLOT_UP);
        let (w_down_slot, _) = text_extent(screen, SLOT_DOWN);
        let (w_cpu_slot, _) = text_extent(screen, SLOT_CPU);
        let (w_ram_slot, _) = text_extent(screen, SLOT_RAM);
        let layout = rows(screen);
        let _ = SelectObject(screen, old);
        let _ = ReleaseDC(None, screen);

        let left_w = w_up.max(w_down).max(w_up_slot).max(w_down_slot);
        let right_w = w_cpu.max(w_ram).max(w_cpu_slot).max(w_ram_slot);
        let width = left_w + COL_GAP + right_w + PAD_X * 2;
        Ok((width.max(48), layout.height.max(20)))
    }
}

/// 指标/槽位字符串很短；返回写入的 UTF-16 单元数。
fn encode_utf16_stack(text: &str, wide: &mut [u16]) -> usize {
    let mut n = 0usize;
    for unit in text.encode_utf16() {
        if n >= wide.len() {
            break;
        }
        wide[n] = unit;
        n += 1;
    }
    n
}

fn text_extent(hdc: HDC, text: &str) -> (i32, i32) {
    let mut wide = [0u16; 48];
    let n = encode_utf16_stack(text, &mut wide);
    let mut size = SIZE::default();
    if n > 0 {
        unsafe {
            let _ = GetTextExtentPoint32W(hdc, &wide[..n], &mut size);
        }
    }
    (size.cx, size.cy)
}

/// Restore the original bitmap before releasing the DIB.
struct SelectedBitmap {
    dc: HDC,
    previous: HGDIOBJ,
}

impl SelectedBitmap {
    unsafe fn new(dc: HDC, bitmap: HBITMAP) -> Option<Self> {
        let previous = unsafe { SelectObject(dc, bitmap.into()) };
        if previous.is_invalid() {
            return None;
        }
        Some(Self { dc, previous })
    }
}

impl Drop for SelectedBitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.previous);
        }
    }
}

/// 光栅化并 `UpdateLayeredWindow`：同一 DIB，避免中间 `Vec` 与二次位图。
fn present_layered(state: &TaskbarWindowState, hwnd: HWND) -> bool {
    let (w, h) = state.surface_size;
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return false;
        }
        let mem = CreateCompatibleDC(Some(screen));
        let _ = ReleaseDC(None, screen);
        if mem.is_invalid() {
            return false;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem);
            return false;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem);
            return false;
        }
        let Some(selected) = SelectedBitmap::new(mem, dib) else {
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem);
            return false;
        };
        let old_font = SelectObject(mem, state.font.into());
        let count = w as usize * h as usize;
        let light_text = state.light_text;
        // GDI 持有位图的写入路径，绘制期间不保留 Rust 切片。第 4 字节稍后重算。
        bits.cast::<u32>()
            .write_bytes(if light_text { 0 } else { 0xff }, count);
        let _ = SetTextColor(mem, COLORREF(if light_text { 0x00FF_FFFF } else { 0 }));
        let _ = SetBkMode(mem, TRANSPARENT);
        let layout = rows(mem);
        let shift = (h - layout.height) / 2;
        let (w_up, _) = text_extent(mem, &state.up);
        let (w_down, _) = text_extent(mem, &state.down);
        let (w_up_slot, _) = text_extent(mem, SLOT_UP);
        let (w_down_slot, _) = text_extent(mem, SLOT_DOWN);
        let left_w = w_up.max(w_down).max(w_up_slot).max(w_down_slot);
        let x_left = PAD_X;
        let x_right = PAD_X + left_w + COL_GAP;
        let y0 = layout.y0 + shift;
        let y1 = layout.y1 + shift;
        draw_line(mem, &state.up, x_left, y0);
        draw_line(mem, &state.cpu, x_right, y0);
        draw_line(mem, &state.down, x_left, y1);
        draw_line(mem, &state.ram, x_right, y1);
        let flushed = GdiFlush().as_bool();
        if flushed {
            // 32bpp DIB 各行无需额外填充。同步后独占访问，切片在提交给 GDI 前失效。
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), count);
            apply_coverage(pixels, light_text);
        }
        let size = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let presented = flushed
            && SURFACE.get() == Some(hwnd)
            && UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&size),
                Some(mem),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .is_ok();
        let _ = SelectObject(mem, old_font);
        drop(selected);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
        presented
    }
}

fn apply_coverage(pixels: &mut [u32], light_text: bool) {
    for pixel in pixels {
        let v = *pixel;
        let b = v & 0xFF;
        let g = (v >> 8) & 0xFF;
        let r = (v >> 16) & 0xFF;
        let raw = if light_text {
            r.max(g).max(b)
        } else {
            255 - (r * 30 + g * 59 + b * 11) / 100
        };
        let a = deepen_coverage(raw);
        *pixel = if a < 2 {
            0
        } else if light_text {
            premult_bgra(255, 255, 255, a)
        } else {
            premult_bgra(0, 0, 0, a)
        };
    }
}

fn premult_bgra(r: u32, g: u32, b: u32, a: u32) -> u32 {
    let r = r * a / 255;
    let g = g * a / 255;
    let b = b * a / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

fn deepen_coverage(a: u32) -> u32 {
    let a = a.min(255);
    if a < 2 {
        return 0;
    }
    (a + (a * (255 - a)) / 365).min(255)
}

fn draw_line(hdc: HDC, text: &str, x: i32, y: i32) {
    if text.is_empty() {
        return;
    }
    let mut wide = [0u16; 48];
    let n = encode_utf16_stack(text, &mut wide);
    if n == 0 {
        return;
    }
    unsafe {
        let _ = TextOutW(hdc, x, y, &wide[..n]);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            // 分层窗口的像素来自 UpdateLayeredWindow，不是这块 GDI 表面；这里只消掉脏区。
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONUP => LRESULT(0),
        WM_RBUTTONDOWN | WM_RBUTTONUP => LRESULT(0),
        WM_DESTROY | WM_NCDESTROY => {
            if SURFACE.get() == Some(hwnd) {
                SURFACE.set(None);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocation_handles_initial_position_and_negative_monitors() {
        assert!(position_changed(i32::MIN, 1800));
        assert!(position_changed(-1920, 1920));
        assert!(!position_changed(-2, 0));
        assert!(!geometry_due(Duration::ZERO));
        assert!(!geometry_due(GEOMETRY_RECHECK - Duration::from_nanos(1)));
        assert!(geometry_due(GEOMETRY_RECHECK));
    }

    #[test]
    fn strip_uses_physical_edges_across_monitors() {
        let bar = RECT {
            left: 1920,
            top: 1548,
            right: 4800,
            bottom: 1620,
        };
        let notify = RECT { left: 4500, ..bar };
        assert_eq!(font_height_px(144, 10), -20);
        assert_eq!(
            place_strip(bar, Some(notify), Some(4250), 360, 48),
            (3888, 1560, 360, 48)
        );
        assert_eq!(
            place_strip(bar, Some(notify), None, 360, 48),
            (4138, 1560, 360, 48)
        );
        let vertical = RECT {
            left: -1920,
            top: -300,
            right: -1872,
            bottom: 780,
        };
        let tray = RECT {
            top: 670,
            ..vertical
        };
        assert_eq!(
            place_strip(vertical, Some(tray), None, 240, 32),
            (-1920, 636, 48, 32)
        );
    }

    #[test]
    fn both_dib_backgrounds_become_transparent_after_rasterization() {
        let mut pixels = [0, 0x00ff_ffff];
        apply_coverage(&mut pixels, true);
        assert_eq!(pixels, [0, 0xffff_ffff]);
        let mut pixels = [0xffff_ffff, 0];
        apply_coverage(&mut pixels, false);
        assert_eq!(pixels, [0, 0xff00_0000]);
    }

    #[test]
    fn disabled_strip_does_not_create_a_surface_on_startup() {
        install(10, false).unwrap();
        assert!(SURFACE.get().is_none());
        shutdown();
    }

    #[test]
    fn strip_recovers_after_native_destruction_without_touching_explorer() {
        use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongPtrW, WS_VISIBLE};

        // 隐藏的纵向宿主，不访问真实任务栏或小组件 UIA。
        let mut state = new_state(10, None).unwrap();
        state.cpu = cell_cpu("42%");
        let font = state.font;
        relocate_and_paint(&mut state, None, true);
        assert!(SURFACE.get().is_none());
        STATE.set(Some(state));
        let host = create_surface(640, 800).unwrap();
        let refresh = |taskbar| {
            STATE.with_borrow_mut(|slot| {
                relocate_and_paint(slot.as_mut().unwrap(), taskbar, false);
            })
        };
        refresh(Some(host));
        let first = SURFACE.get().unwrap();
        assert_eq!(unsafe { GetAncestor(first, GA_PARENT) }, host);
        refresh(Some(host));
        assert_eq!(SURFACE.get(), Some(first));

        // 窗口过程与 STATE 的可变借用重入；原生销毁后不能再使用旧句柄。
        STATE.with_borrow_mut(|_| unsafe { DestroyWindow(first).unwrap() });
        assert!(SURFACE.get().is_none());
        refresh(Some(host));
        let recovered = SURFACE.get().unwrap();
        STATE.with_borrow(|slot| {
            let state = slot.as_ref().unwrap();
            assert_eq!(state.font, font);
            assert_eq!(state.cpu, "CPU: 42%");
            assert_eq!(unsafe { GetAncestor(recovered, GA_PARENT) }, host);
            let mut rect = RECT::default();
            unsafe { GetWindowRect(recovered, &mut rect).unwrap() };
            assert_eq!(
                (rect.right - rect.left, rect.bottom - rect.top),
                (state.width, state.height)
            );
            assert_ne!(
                unsafe { GetWindowLongPtrW(recovered, GWL_STYLE) } as u32 & WS_VISIBLE.0,
                0
            );
            assert!(present_layered(state, recovered));
        });

        refresh(None);
        assert!(SURFACE.get().is_none());
        refresh(Some(host));
        assert!(SURFACE.get().is_some());
        set_enabled(false);
        assert!(SURFACE.get().is_none());
        refresh(Some(host));
        assert!(SURFACE.get().is_none());
        shutdown();
        shutdown();
        unsafe { DestroyWindow(host).unwrap() };
    }

    #[test]
    fn replacement_host_restores_unclipped_surface_and_survives_strip_shutdown() {
        STATE.set(Some(new_state(10, None).unwrap()));
        let narrow = create_surface(32, 800).unwrap();
        let replacement = create_surface(640, 800).unwrap();
        STATE.with_borrow_mut(|slot| {
            let state = slot.as_mut().unwrap();
            relocate_and_paint(state, Some(narrow), false);
            assert_eq!(state.surface_size.0, 32);
            relocate_and_paint(state, Some(replacement), false);
            let hwnd = SURFACE.get().unwrap();
            assert_eq!(unsafe { GetAncestor(hwnd, GA_PARENT) }, replacement);
            assert_eq!(state.surface_size.0, state.width);
            unsafe { DestroyWindow(narrow).unwrap() };
            assert_eq!(SURFACE.get(), Some(hwnd));
        });
        shutdown();
        assert!(SURFACE.get().is_none());
        unsafe { DestroyWindow(replacement).unwrap() };
    }

    #[test]
    fn bitmap_is_deselected_before_deletion() {
        use windows::Win32::Graphics::Gdi::CreateBitmap;
        unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let bitmap = CreateBitmap(8, 8, 1, 1, None);
            assert!(!bitmap.is_invalid());
            let guard = SelectedBitmap::new(dc, bitmap).unwrap();
            drop(guard);
            assert!(DeleteObject(bitmap.into()).as_bool());
            assert!(DeleteDC(dc).as_bool());
        }
    }

    #[test]
    fn font_height_matches_msdn_muldiv() {
        // 96dpi：MulDiv(pt,96,72)
        assert_eq!(font_height_px(96, 9), -12);
        assert_eq!(font_height_px(96, 10), -13);
        assert_eq!(font_height_px(96, 11), -15);
        assert_eq!(font_height_px(96, 12), -16);
        assert_ne!(font_height_px(96, 10), font_height_px(96, 11));
        assert_ne!(font_height_px(96, 11), font_height_px(96, 12));
        // 120dpi（125%）
        assert_eq!(font_height_px(120, 10), -17);
        assert_eq!(font_height_px(120, 11), -18);
        assert_eq!(font_height_px(120, 12), -20);
    }

    #[test]
    fn taskbar_font_covers_metric_labels_without_font_fallback() {
        use windows::Win32::Graphics::Gdi::{
            GGI_MARK_NONEXISTING_GLYPHS, GetGlyphIndicesW, GetTextFaceW,
        };

        let mut text: Vec<u16> = (0x20..=0x7e).collect();
        let unavailable = CpuNetworkSnapshot::unavailable();
        for label in [
            cell_cpu(&unavailable.cpu_label()),
            cell_ram(&MemorySection::unavailable("").percent_label()),
            cell_up(&unavailable.upload_label()),
            cell_down(&unavailable.download_label()),
        ] {
            text.extend(label.encode_utf16());
        }
        for rate in [1.0, 1024.0, 1048576.0, 1073741824.0] {
            text.extend(crate::system_metrics::format_rate(rate).encode_utf16());
        }

        let font = create_font(96, DEFAULT_FONT_POINT_SIZE).unwrap();
        let mut face = [0u16; 64];
        let mut glyphs = vec![0u16; text.len()];
        let count = unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let previous = SelectObject(dc, font.into());
            GetTextFaceW(dc, Some(&mut face));
            let count = GetGlyphIndicesW(
                dc,
                PCWSTR(text.as_ptr()),
                text.len() as i32,
                glyphs.as_mut_ptr(),
                GGI_MARK_NONEXISTING_GLYPHS,
            );
            let _ = SelectObject(dc, previous);
            let _ = DeleteDC(dc);
            let _ = DeleteObject(font.into());
            count
        };
        assert_eq!(
            String::from_utf16_lossy(&face).trim_end_matches('\0'),
            FONT_FACE
        );
        assert_eq!(count as usize, text.len());
        for (code, glyph) in text.into_iter().zip(glyphs) {
            assert_ne!(glyph, u16::MAX, "missing U+{code:04X}");
        }
    }

    #[test]
    fn measure_size_positive() {
        ensure_font_loaded();
        let font = create_font(96, DEFAULT_FONT_POINT_SIZE).expect("font");
        let (w, h) = measure_grid(font, "↑: 1.0 KB/s", "↓: 2.0 KB/s", "CPU: 10%", "RAM: 50%")
            .expect("extent");
        unsafe {
            let screen = GetDC(None);
            assert!(!screen.is_invalid());
            let old = SelectObject(screen, font.into());
            let layout = rows(screen);
            let mut tm = TEXTMETRICW::default();
            let _ = GetTextMetricsW(screen, &mut tm);
            let _ = SelectObject(screen, old);
            let _ = ReleaseDC(None, screen);
            let _ = DeleteObject(font.into());
            let full_cells = tm.tmHeight * 2 + 1 + PAD_Y * 2;
            assert!(layout.height < full_cells);
            let glyph_top = layout.y0 + tm.tmInternalLeading;
            let glyph_bottom = layout.y1 + tm.tmAscent;
            assert_eq!(glyph_top, layout.height - glyph_bottom + 4);
            assert!(glyph_top >= tm.tmDescent);
            assert_eq!(h, layout.height.max(20));
        }
        assert!(w > 20);
        assert!(h > 10);
    }

    #[test]
    fn glyph_ink_vertical_center() {
        ensure_font_loaded();
        let font = create_font(96, DEFAULT_FONT_POINT_SIZE).expect("font");
        unsafe {
            let screen = GetDC(None);
            assert!(!screen.is_invalid());
            let mem = CreateCompatibleDC(Some(screen));
            let _ = ReleaseDC(None, screen);
            assert!(!mem.is_invalid());
            let old = SelectObject(mem, font.into());
            let layout = rows(mem);
            let w = 420;
            let h = layout.height.max(1);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib =
                CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).expect("dib");
            let selected = SelectedBitmap::new(mem, dib).unwrap();
            let _ = SelectObject(mem, font.into());
            assert!(!bits.is_null());
            let count = w as usize * h as usize;
            bits.cast::<u32>().write_bytes(0, count);
            let _ = SetTextColor(mem, COLORREF(0x00FF_FFFF));
            let _ = SetBkMode(mem, TRANSPARENT);
            draw_line(mem, "↑: 12.3 MB/s", PAD_X, layout.y0);
            draw_line(mem, "CPU: 10%", 200, layout.y0);
            draw_line(mem, "↓: 12.3 MB/s", PAD_X, layout.y1);
            draw_line(mem, "RAM: 50%", 200, layout.y1);
            assert!(GdiFlush().as_bool());
            let px = std::slice::from_raw_parts(bits.cast::<u32>(), count);
            let mut min_y = h;
            let mut max_y = -1;
            let mut weight = 0i64;
            let mut moment = 0i64;
            for y in 0..h {
                let row = &px[(y * w) as usize..(y * w + w) as usize];
                let mut row_w = 0i64;
                for p in row {
                    let v = (*p & 0xFF) as i64;
                    if v > 8 {
                        row_w += v;
                    }
                }
                if row_w > 0 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                    weight += row_w;
                    moment += row_w * i64::from(y);
                }
            }
            let _ = SelectObject(mem, old);
            drop(selected);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem);
            let _ = DeleteObject(font.into());
            let centroid = moment / weight.max(1);
            let win_mid_sum = i64::from(h - 1);
            assert!(
                (centroid * 2 - win_mid_sum).abs() <= 1,
                "centroid {centroid} h {h}"
            );
        }
    }

    #[test]
    fn cells_match_traffic_monitor_shape() {
        assert_eq!(cell_up("1KB/s"), "↑: 1KB/s");
        assert_eq!(cell_down("2KB/s"), "↓: 2KB/s");
        assert_eq!(cell_cpu("10%"), "CPU: 10%");
        assert_eq!(cell_ram("38%"), "RAM: 38%");
    }
}
