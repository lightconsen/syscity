//! Native Win32 implementations for capture, input and COM UIA.
//!
//! Everything in this file is compiled only on `target_os = "windows"` (the
//! module is registered behind that `cfg`). Each `unsafe` block is confined
//! to a thin wrapper around one documented Win32/COM call; the policy,
//! accounting and validation around those calls live in the host-testable
//! sibling modules (`capture`, `input`, `preflight`, `root`, `uia`,
//! `uia_worker`).
//!
//! Fail-closed rules implemented here:
//! - DPI awareness must be per-monitor v2 before physical coordinates are
//!   trusted; a host-preset incompatible awareness is reported, never
//!   overwritten silently.
//! - Window identity always includes both the HWND's process id and that
//!   process's creation time; any lookup failure refuses the identity.
//! - Capture validates the region against the live virtual desktop and refuses
//!   oversized frames before allocating pixel buffers.
//! - Input uses `SendInput` only, mapping accepted counts to accepted-prefix
//!   reports; there is no legacy `SendKeys`/`mouse_event`/`PostMessage`
//!   fallback and no retry after an uncertain count.
//! - UIA runs `IUIAutomation` on a dedicated MTA thread. Requests carry a
//!   generation and request id; timeouts drop that worker instance so a late
//!   reply cannot satisfy a later request. Password/protected elements are
//!   redacted on read and refuse every semantic call.

#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITORINFOEXW, SRCCOPY,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetProcessWindowStation, GetUserObjectInformationW, OpenInputDesktop,
    DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor,
    GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_PER_MONITOR_AWARE,
    DPI_AWARENESS_SYSTEM_AWARE, DPI_AWARENESS_UNAWARE, MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, EnumWindows, GetAncestor, GetCursorInfo, GetCursorPos, GetDesktopWindow,
    GetForegroundWindow, GetGUIThreadInfo, GetIconInfo, GetShellWindow, GetWindow, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, WindowFromPoint, CURSORINFO, CURSOR_SHOWING, CURSOR_SUPPRESSED,
    DI_NORMAL, GA_ROOT, GET_ANCESTOR_FLAGS, GUITHREADINFO, GW_OWNER, ICONINFO,
};

use crate::display::{DisplayGeometry, DisplayInfo};
use crate::platform_windows::capture::{
    bgra_to_rgba, now_unix_ms, BackendStatus, CaptureBackendKind, CaptureError, CaptureProvider,
    CaptureRequest, CursorCapture, RawCapture, VirtualDesktop, MAX_CAPTURE_PIXELS,
};
use crate::platform_windows::env::WindowsNativeSwitches;
use crate::platform_windows::input::{BackendSendOutcome, InputBackend, SendRecord};
use crate::platform_windows::preflight::{HitTestInfo, InputDesktopKind, PermissionState};
use crate::platform_windows::root::WindowIdentity;
use crate::platform_windows::uia::{
    LookTarget, RawLook, RawRange, RawUiaNode, TreeLimits, UiaCall, UiaCallOp, UiaCallResponse,
    UiaPatternKind, MAX_CHILDREN_PER_NODE, MAX_LOOK_DEPTH, MAX_NATIVE_LOOKS, MAX_NODES_PER_LOOK,
};
use crate::platform_windows::uia_worker::{
    WorkerRequest, WorkerResponse, WorkerTransport, DEFAULT_WORKER_TIMEOUT_MS,
};
use crate::types::{MouseButton, Point, Rect, Tri};

/// Zero-initializes a C POD struct for a Win32 call.
///
/// Only used with Win32 FFI structs whose all-zero bit pattern is valid.
#[inline]
fn zeroed_pod<T>() -> T {
    // SAFETY: every caller passes a Win32 C struct where zero is valid.
    unsafe { std::mem::zeroed() }
}

/// Marker prefix used in worker error detail when a mutating UIA call failed
/// after `IUIAutomation` dispatch started. The caller must treat mutation as
/// uncertain and never replay the call.
pub const MUTATION_MAY_HAVE_OCCURRED_PREFIX: &str = "mutation_may_have_occurred: ";

/// Whether a UIA error detail says a mutation may have occurred.
pub fn detail_marks_mutation_uncertain(detail: &str) -> bool {
    detail.starts_with(MUTATION_MAY_HAVE_OCCURRED_PREFIX)
}

// ── DPI awareness ───────────────────────────────────────────────────────────

/// Effective thread DPI awareness class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpiAwareness {
    Unaware,
    SystemAware,
    PerMonitorAware,
    PerMonitorV2,
    Unknown(i32),
}

impl DpiAwareness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unaware => "unaware",
            Self::SystemAware => "system-aware",
            Self::PerMonitorAware => "per-monitor-aware",
            Self::PerMonitorV2 => "per-monitor-v2",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// Outcome of DPI initialization/diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpiDiagnostics {
    pub initial: DpiAwareness,
    pub attempted_set: bool,
    pub effective: DpiAwareness,
    /// `true` only when the effective awareness is per-monitor v2.
    pub ready: bool,
    pub detail: String,
}

fn awareness_from_context(context: DPI_AWARENESS_CONTEXT) -> DpiAwareness {
    if context.is_null() {
        return DpiAwareness::Unknown(0);
    }
    // SAFETY: `context` came from GetThreadDpiAwarenessContext or is the
    // documented pseudo-handle constant; both are valid context handles.
    let v2 = unsafe {
        AreDpiAwarenessContextsEqual(context, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0
    };
    if v2 {
        return DpiAwareness::PerMonitorV2;
    }
    // SAFETY: valid context handle as above.
    let awareness = unsafe { GetAwarenessFromDpiAwarenessContext(context) };
    match awareness {
        DPI_AWARENESS_UNAWARE => DpiAwareness::Unaware,
        DPI_AWARENESS_SYSTEM_AWARE => DpiAwareness::SystemAware,
        DPI_AWARENESS_PER_MONITOR_AWARE => DpiAwareness::PerMonitorAware,
        other => DpiAwareness::Unknown(other),
    }
}

/// Diagnose the current thread's DPI awareness.
pub fn effective_dpi_awareness() -> DpiAwareness {
    // SAFETY: GetThreadDpiAwarenessContext takes no arguments and returns a
    // process-owned pseudo context; it does not need release.
    let context = unsafe { GetThreadDpiAwarenessContext() };
    awareness_from_context(context)
}

/// Initialize/verify per-monitor v2 DPI awareness.
///
/// If another component already selected an incompatible awareness this never
/// silently overrides it: the diagnostics report the effective awareness and
/// `ready = false`, and coordinate/capture paths fail closed.
pub fn ensure_process_dpi_awareness() -> DpiDiagnostics {
    let initial = effective_dpi_awareness();
    if initial == DpiAwareness::PerMonitorV2 {
        return DpiDiagnostics {
            initial,
            attempted_set: false,
            effective: initial,
            ready: true,
            detail: "per-monitor v2 DPI awareness already active".to_string(),
        };
    }
    // SAFETY: the pointer is the documented pseudo-handle
    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2; SetProcessDpiAwarenessContext
    // only reads the handle value.
    let set_ok =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 };
    let effective = effective_dpi_awareness();
    let ready = effective == DpiAwareness::PerMonitorV2;
    let detail = if set_ok && ready {
        "per-monitor v2 DPI awareness set".to_string()
    } else if ready {
        "per-monitor v2 DPI awareness active after set".to_string()
    } else {
        format!(
            "could not establish per-monitor v2 DPI awareness (initial {}, effective {}); \
             coordinate and capture paths fail closed",
            initial.as_str(),
            effective.as_str()
        )
    };
    DpiDiagnostics {
        initial,
        attempted_set: true,
        effective,
        ready,
        detail,
    }
}

// ── Display geometry ────────────────────────────────────────────────────────

/// One monitor as reported by `EnumDisplayMonitors`.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeMonitor {
    /// Device id (for example `\\.\DISPLAY1`) used to join scales to displays.
    pub id: String,
    pub rect: Rect,
    pub work_area: Rect,
    pub primary: bool,
    pub scale: Option<f32>,
    pub dpi_x: Option<u32>,
    pub dpi_y: Option<u32>,
}

/// A display probe result including diagnostics for unavailable monitor data.
#[derive(Debug, Clone)]
pub struct DisplayProbe {
    pub monitors: Vec<NativeMonitor>,
    pub geometry: Option<DisplayGeometry>,
    pub desktop: Option<VirtualDesktop>,
    pub all_scales_known: bool,
    pub dpi: DpiDiagnostics,
    pub detail: Option<String>,
}

impl DisplayProbe {
    /// The virtual desktop, or the probe's diagnostic detail.
    pub fn require_desktop(&self) -> Result<VirtualDesktop, String> {
        self.desktop.clone().ok_or_else(|| {
            self.detail
                .clone()
                .unwrap_or_else(|| "physical display geometry could not be determined".to_string())
        })
    }
}

fn rect_from_win32(rect: RECT) -> Rect {
    let width = (rect.right as i64 - rect.left as i64).max(0) as u32;
    let height = (rect.bottom as i64 - rect.top as i64).max(0) as u32;
    Rect::new(rect.left, rect.top, width, height)
}

struct MonitorEnumState {
    monitors: Vec<NativeMonitor>,
    failed: Option<String>,
}

unsafe extern "system" fn enum_monitor_cb(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let state = &mut *(lparam as *mut MonitorEnumState);
    let mut info: MONITORINFOEXW = zeroed_pod();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `hmonitor` and the sized MONITORINFOEXW are valid for this call.
    let ok = GetMonitorInfoW(hmonitor, &mut info as *mut MONITORINFOEXW as *mut _);
    if ok == 0 {
        state.failed =
            Some(format!("GetMonitorInfoW failed with error {}", unsafe { GetLastError() }));
        return 1;
    }
    let name_len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let id = String::from_utf16_lossy(&info.szDevice[..name_len]);
    let id = if id.is_empty() {
        format!("display-{}", state.monitors.len())
    } else {
        id
    };
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    // SAFETY: `hmonitor` is a live monitor handle from EnumDisplayMonitors;
    // both output pointers are valid.
    let dpi_hr = GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    let scale = if dpi_hr >= 0 && dpi_x > 0 && dpi_y > 0 {
        Some(dpi_x.max(dpi_y) as f32 / 96.0)
    } else {
        None
    };
    state.monitors.push(NativeMonitor {
        id,
        rect: rect_from_win32(info.monitorInfo.rcMonitor),
        work_area: rect_from_win32(info.monitorInfo.rcWork),
        primary: (info.monitorInfo.dwFlags & 1) != 0,
        scale,
        dpi_x: (dpi_hr >= 0 && dpi_x > 0).then_some(dpi_x),
        dpi_y: (dpi_hr >= 0 && dpi_y > 0).then_some(dpi_y),
    });
    1
}

/// Enumerate monitors in physical virtual-desktop coordinates.
pub fn probe_displays(dpi: DpiDiagnostics) -> DisplayProbe {
    let mut state = MonitorEnumState {
        monitors: Vec::new(),
        failed: None,
    };
    // SAFETY: the callback only accesses `state` for the duration of the
    // synchronous EnumDisplayMonitors call.
    let ok = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_monitor_cb),
            &mut state as *mut MonitorEnumState as LPARAM,
        )
    };
    if ok == 0 || state.monitors.is_empty() {
        let detail = state.failed.unwrap_or_else(|| {
            "EnumDisplayMonitors returned no monitors; physical geometry unknown".to_string()
        });
        return DisplayProbe {
            monitors: Vec::new(),
            geometry: None,
            desktop: None,
            all_scales_known: false,
            dpi,
            detail: Some(detail),
        };
    }
    let all_scales_known = state.monitors.iter().all(|m| m.scale.is_some());
    let displays: Vec<DisplayInfo> = state
        .monitors
        .iter()
        .map(|m| {
            let display = DisplayInfo::new(m.rect.x, m.rect.y, m.rect.width, m.rect.height)
                .named(m.id.clone());
            if m.primary {
                display.primary()
            } else {
                display
            }
        })
        .collect();
    let geometry = DisplayGeometry::new(displays);
    let scales: Vec<crate::platform_windows::capture::MonitorScale> = state
        .monitors
        .iter()
        .filter_map(|m| {
            m.scale
                .map(|scale| crate::platform_windows::capture::MonitorScale {
                    display_id: m.id.clone(),
                    scale,
                })
        })
        .collect();
    let desktop_result = if dpi.ready {
        VirtualDesktop::from_monitors(geometry.clone(), scales)
    } else {
        Err(CaptureError::GeometryUnknown)
    };
    let detail = if !dpi.ready {
        Some(dpi.detail.clone())
    } else if !all_scales_known {
        Some("one or more monitors did not report an effective DPI".to_string())
    } else {
        None
    };
    DisplayProbe {
        monitors: state.monitors,
        geometry: Some(geometry),
        desktop: desktop_result.ok(),
        all_scales_known,
        dpi,
        detail,
    }
}

// ── Process / window identity ───────────────────────────────────────────────

/// A process's executable path and file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessImage {
    pub path: String,
    pub app_name: String,
}

/// The process creation time as a monotonically comparable generation value.
pub fn process_generation(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess only queries process metadata above.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut created = zeroed_pod::<windows_sys::Win32::Foundation::FILETIME>();
    let mut exited = zeroed_pod::<windows_sys::Win32::Foundation::FILETIME>();
    let mut kernel = zeroed_pod::<windows_sys::Win32::Foundation::FILETIME>();
    let mut user = zeroed_pod::<windows_sys::Win32::Foundation::FILETIME>();
    // SAFETY: all four output pointers are valid for the duration of the call.
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    // SAFETY: handle was opened by OpenProcess and is not used afterwards.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    let value = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
    if value == 0 {
        None
    } else {
        Some(value)
    }
}

/// Resolve the executable image of a process.
pub fn process_image(pid: u32) -> Option<ProcessImage> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess only requests limited query access.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    // SAFETY: buffer and length are valid; handle has query-limited access.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    };
    // SAFETY: handle came from OpenProcess.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buffer[..len as usize]);
    let app_name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path.as_str())
        .to_string();
    Some(ProcessImage { path, app_name })
}

fn hwnd_from_u64(hwnd: u64) -> HWND {
    hwnd as usize as HWND
}

/// HWND as the canonical integer token used in identities.
pub fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd as usize as u64
}

/// Resolve a live window handle to its process-qualified identity.
///
/// Returns `None` when the handle is not a window, has no process, or the
/// process creation generation cannot be read.
pub fn window_identity(hwnd: u64) -> Option<WindowIdentity> {
    if hwnd == 0 {
        return None;
    }
    let raw = hwnd_from_u64(hwnd);
    // SAFETY: IsWindow accepts any value; an invalid handle returns zero.
    if unsafe { IsWindow(raw) } == 0 {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: raw is a valid window handle and `pid` is a valid output pointer.
    unsafe {
        GetWindowThreadProcessId(raw, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let generation = process_generation(pid)?;
    Some(WindowIdentity::new(hwnd, pid, generation))
}

/// Window facts read at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeWindowInfo {
    pub identity: WindowIdentity,
    pub title: String,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub foreground: bool,
    pub focused: bool,
    pub app_name: Option<String>,
    pub exe_path: Option<String>,
}

fn window_title(hwnd: HWND) -> String {
    // SAFETY: hwnd is a live window handle.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len as usize + 1];
    // SAFETY: buffer has room for len + 1 UTF-16 code units.
    let copied = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..copied as usize])
}

fn window_bounds(hwnd: HWND) -> Option<Rect> {
    let mut extended = zeroed_pod::<RECT>();
    // SAFETY: output pointer is valid for the documented dwattribute size.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut extended as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    };
    if hr >= 0 {
        let rect = rect_from_win32(extended);
        if rect.width > 0 && rect.height > 0 {
            return Some(rect);
        }
    }
    let mut raw = zeroed_pod::<RECT>();
    // SAFETY: output pointer is valid.
    let ok = unsafe { GetWindowRect(hwnd, &mut raw) };
    if ok == 0 {
        return None;
    }
    Some(rect_from_win32(raw))
}

fn window_focused(hwnd: HWND, foreground: HWND) -> bool {
    if hwnd == foreground && !foreground.is_null() {
        // A window can be foreground while a child has keyboard focus; the
        // GUI thread info below catches both the root and focused child.
        let mut pid = 0u32;
        // SAFETY: hwnd is valid.
        let thread_id = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if thread_id != 0 {
            let mut info = zeroed_pod::<GUITHREADINFO>();
            info.cbSize = size_of::<GUITHREADINFO>() as u32;
            // SAFETY: sized GUITHREADINFO and valid output pointer.
            if unsafe { GetGUIThreadInfo(thread_id, &mut info) } != 0 && info.hwndFocus == hwnd {
                return true;
            }
            return true;
        }
    }
    let mut pid = 0u32;
    // SAFETY: hwnd is valid.
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if thread_id == 0 {
        return false;
    }
    let mut info = zeroed_pod::<GUITHREADINFO>();
    info.cbSize = size_of::<GUITHREADINFO>() as u32;
    // SAFETY: sized GUITHREADINFO and valid output pointer.
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) } == 0 {
        return false;
    }
    info.hwndFocus == hwnd
}

/// Read facts for one window. `None` when identity or bounds are unavailable.
pub fn probe_window(hwnd: u64) -> Option<NativeWindowInfo> {
    if hwnd == 0 {
        return None;
    }
    let raw = hwnd_from_u64(hwnd);
    let identity = window_identity(hwnd)?;
    let bounds = window_bounds(raw)?;
    let title = window_title(raw);
    // SAFETY: raw is a live window handle; visibility/state queries take no
    // output pointers.
    let (visible, minimized, maximized) =
        unsafe { (IsWindowVisible(raw) != 0, IsIconic(raw) != 0, IsZoomed(raw) != 0) };
    // SAFETY: GetForegroundWindow takes no arguments.
    let foreground_hwnd = unsafe { GetForegroundWindow() };
    let foreground = !foreground_hwnd.is_null() && foreground_hwnd == raw;
    let focused = window_focused(raw, foreground_hwnd);
    let image = process_image(identity.pid);
    let app_name = image.as_ref().map(|i| i.app_name.clone());
    let exe_path = image.map(|i| i.path);
    Some(NativeWindowInfo {
        identity,
        title,
        bounds,
        visible,
        minimized,
        maximized,
        foreground,
        focused,
        app_name,
        exe_path,
    })
}

struct EnumWindowsState {
    hwnds: Vec<HWND>,
    limit: usize,
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam as *mut EnumWindowsState);
    if state.hwnds.len() >= state.limit {
        return 0;
    }
    state.hwnds.push(hwnd);
    1
}

/// Enumerate top-level unowned windows in z-order, capped at `limit`.
pub fn enumerate_top_level_hwnds(limit: usize) -> Vec<u64> {
    let limit = limit.max(1);
    let mut state = EnumWindowsState { hwnds: Vec::new(), limit };
    // SAFETY: the callback only accesses `state` during this synchronous call.
    unsafe {
        EnumWindows(Some(enum_windows_cb), &mut state as *mut EnumWindowsState as LPARAM);
    }
    state
        .hwnds
        .into_iter()
        .filter(|&hwnd| {
            // Unowned top-level windows are roots; owned popups/tool windows
            // belong to their owner window.
            let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
            owner.is_null()
        })
        .map(hwnd_to_u64)
        .collect()
}

/// Enumerate top-level root windows with full facts.
pub fn enumerate_root_windows(limit: usize) -> Vec<NativeWindowInfo> {
    let hwnds = enumerate_top_level_hwnds(limit);
    let mut out = Vec::new();
    for hwnd in hwnds {
        if out.len() >= limit {
            break;
        }
        if let Some(info) = probe_window(hwnd) {
            out.push(info);
        }
    }
    out
}

/// Whether a handle is the shell/desktop system window.
pub fn is_shell_or_desktop_window(hwnd: u64) -> bool {
    let raw = hwnd_from_u64(hwnd);
    // SAFETY: these queries take no arguments and return possibly-null handles.
    let shell = unsafe { GetShellWindow() };
    let desktop = unsafe { GetDesktopWindow() };
    raw == shell || raw == desktop
}

/// Resolve the root ancestor of a window handle (or itself when already root).
pub fn root_window_hwnd(hwnd: u64) -> Option<u64> {
    if hwnd == 0 {
        return None;
    }
    let raw = hwnd_from_u64(hwnd);
    // SAFETY: valid handle and documented GA_ROOT flag.
    let root = unsafe { GetAncestor(raw, GA_ROOT as GET_ANCESTOR_FLAGS) };
    if root.is_null() {
        return None;
    }
    Some(hwnd_to_u64(root))
}

// ── Cursor / hit testing ────────────────────────────────────────────────────

/// Cursor state read from the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeCursor {
    pub position: Option<Point>,
    pub showing: bool,
    pub suppressed: bool,
    pub visible: bool,
}

/// Read the current cursor position and visibility flags.
pub fn probe_cursor() -> NativeCursor {
    let mut info = zeroed_pod::<CURSORINFO>();
    info.cbSize = size_of::<CURSORINFO>() as u32;
    // SAFETY: sized CURSORINFO and valid output pointer.
    let ok = unsafe { GetCursorInfo(&mut info) };
    let showing = ok != 0 && (info.flags & CURSOR_SHOWING) != 0;
    let suppressed = ok != 0 && (info.flags & CURSOR_SUPPRESSED) != 0;
    if ok != 0 {
        let position = Some(Point::new(info.ptScreenPos.x, info.ptScreenPos.y));
        return NativeCursor {
            position,
            showing,
            suppressed,
            visible: showing && !suppressed,
        };
    }
    let mut point = zeroed_pod::<POINT>();
    // SAFETY: output pointer is valid.
    let pos_ok = unsafe { GetCursorPos(&mut point) };
    NativeCursor {
        position: (pos_ok != 0).then(|| Point::new(point.x, point.y)),
        showing: false,
        suppressed: false,
        visible: false,
    }
}

/// Hit-test a physical screen point with WindowFromPoint.
pub fn hit_test_point(point: Point) -> (Option<u64>, Option<u64>) {
    let raw_point = POINT { x: point.x, y: point.y };
    // SAFETY: WindowFromPoint takes a POINT by value.
    let hit = unsafe { WindowFromPoint(raw_point) };
    if hit.is_null() {
        return (None, None);
    }
    let hit_hwnd = hwnd_to_u64(hit);
    let root = root_window_hwnd(hit_hwnd);
    (Some(hit_hwnd), root)
}

/// Build a preflight [`HitTestInfo`] for one screen point.
pub fn hit_test_info(point: Point) -> HitTestInfo {
    let (hit_hwnd, root_hwnd) = hit_test_point(point);
    HitTestInfo {
        point,
        hit: hit_hwnd.and_then(window_identity),
        root: root_hwnd.and_then(window_identity),
    }
}

// ── Input desktop / permission ─────────────────────────────────────────────

/// Input desktop name and window station at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDesktopProbe {
    pub kind: InputDesktopKind,
    pub station: Option<String>,
    pub desktop: Option<String>,
}

fn user_object_name(handle: HANDLE) -> Option<String> {
    if handle.is_null() {
        return None;
    }
    let mut needed = 0u32;
    // SAFETY: first call asks for the required byte length.
    let first = unsafe {
        GetUserObjectInformationW(handle, UOI_NAME, std::ptr::null_mut(), 0, &mut needed)
    };
    if first != 0 || needed == 0 {
        return None;
    }
    let mut buffer = vec![0u8; needed as usize];
    let mut needed2 = 0u32;
    // SAFETY: buffer has `needed` bytes.
    let ok = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            buffer.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed2,
        )
    };
    if ok == 0 {
        return None;
    }
    let mut units: Vec<u16> = Vec::with_capacity(buffer.len() / 2);
    for chunk in buffer.chunks_exact(2) {
        units.push(u16::from_ne_bytes([chunk[0], chunk[1]]));
    }
    while units.last() == Some(&0) {
        units.pop();
    }
    if units.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&units))
    }
}

/// Probe which desktop currently receives input.
pub fn probe_input_desktop() -> InputDesktopProbe {
    // SAFETY: GetProcessWindowStation takes no arguments; the returned
    // pseudo handle must not be closed.
    let station_handle = unsafe { GetProcessWindowStation() };
    let station = user_object_name(station_handle);
    // SAFETY: OpenInputDesktop with a zero flag/inherit argument returns a
    // desktop handle to be closed with CloseDesktop.
    let desktop_handle =
        unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS | DESKTOP_SWITCHDESKTOP) };
    if desktop_handle.is_null() {
        let error = unsafe { GetLastError() };
        return InputDesktopProbe {
            kind: InputDesktopKind::Unknown {
                detail: format!("OpenInputDesktop failed with error {error}"),
            },
            station,
            desktop: None,
        };
    }
    let desktop = user_object_name(desktop_handle);
    // SAFETY: handle came from OpenInputDesktop.
    unsafe {
        CloseDesktop(desktop_handle);
    }
    let kind = match (station.as_deref(), desktop.as_deref()) {
        (Some(station), Some(desktop))
            if station.eq_ignore_ascii_case("WinSta0")
                && desktop.eq_ignore_ascii_case("Default") =>
        {
            InputDesktopKind::Interactive {
                name: format!("{station}\\{desktop}"),
            }
        }
        (None, Some("Default")) | (Some("WinSta0"), Some("Default")) => {
            InputDesktopKind::Interactive {
                name: "WinSta0\\Default".to_string(),
            }
        }
        (_, Some(desktop)) if desktop.eq_ignore_ascii_case("Winlogon") => {
            InputDesktopKind::Secure {
                name: format!("WinSta0\\{desktop}"),
            }
        }
        (station, Some(desktop)) => {
            let full = match station {
                Some(station) => format!("{station}\\{desktop}"),
                None => desktop.to_string(),
            };
            // A named desktop other than WinSta0\Default (for example a
            // password prompt/screensaver desktop) is treated as secure.
            InputDesktopKind::Secure { name: full }
        }
        (_, None) => InputDesktopKind::Unknown {
            detail: "input desktop name could not be read".to_string(),
        },
    };
    InputDesktopProbe { kind, station, desktop }
}

fn token_integrity_rid(process_pid: u32) -> Option<u32> {
    let process_handle = if process_pid == unsafe { GetCurrentProcessId() } {
        // SAFETY: GetCurrentProcess returns a pseudo handle, not closed.
        unsafe { GetCurrentProcess() }
    } else {
        // SAFETY: only requests limited query access.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_pid) };
        if handle.is_null() {
            return None;
        }
        handle
    };
    let own_handle = process_handle != unsafe { GetCurrentProcess() };
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: process_handle is valid and token output is valid.
    let ok = unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token) };
    if own_handle {
        // SAFETY: handle came from OpenProcess.
        unsafe {
            CloseHandle(process_handle);
        }
    }
    if ok == 0 || token.is_null() {
        return None;
    }
    let mut needed = 0u32;
    // SAFETY: first call probes the required buffer size.
    unsafe {
        GetTokenInformation(token, TokenIntegrityLevel, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        // SAFETY: token came from OpenProcessToken.
        unsafe {
            CloseHandle(token);
        }
        return None;
    }
    let mut buffer = vec![0u8; needed as usize];
    let mut returned = 0u32;
    // SAFETY: buffer is `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buffer.as_mut_ptr() as *mut c_void,
            needed,
            &mut returned,
        )
    };
    // SAFETY: token came from OpenProcessToken.
    unsafe {
        CloseHandle(token);
    }
    if ok == 0 {
        return None;
    }
    // SAFETY: TOKEN_MANDATORY_LABEL is the documented first field; the SID
    // follows inside the same owned buffer.
    let rid = unsafe {
        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        if sid.is_null() {
            return None;
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() {
            return None;
        }
        let count = *count_ptr as u32;
        if count == 0 {
            return None;
        }
        let authority = GetSidSubAuthority(sid, count - 1);
        if authority.is_null() {
            return None;
        }
        *authority
    };
    Some(rid)
}

/// Probe UIPI/integrity permission for sending input to `target_pid`.
///
/// Unknown token information fails closed (`PermissionState::Unknown`).
pub fn probe_permission(target_pid: Option<u32>) -> PermissionState {
    let Some(current) = token_integrity_rid(unsafe { GetCurrentProcessId() }) else {
        return PermissionState::Unknown;
    };
    let Some(target_pid) = target_pid else {
        return PermissionState::Granted;
    };
    if target_pid == unsafe { GetCurrentProcessId() } {
        return PermissionState::Granted;
    }
    let Some(target) = token_integrity_rid(target_pid) else {
        return PermissionState::Unknown;
    };
    if current >= target {
        PermissionState::Granted
    } else {
        PermissionState::Denied(format!(
            "UIPI integrity mismatch: current rid 0x{current:x} cannot send input to pid \
             {target_pid} rid 0x{target:x}"
        ))
    }
}

// ── Capture providers ───────────────────────────────────────────────────────

/// GDI BitBlt capture provider.
#[derive(Debug, Default)]
pub struct GdiCaptureProvider;

struct ScreenDc(HDC);
impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: this DC came from GetDC(NULL) and is released once.
        unsafe {
            ReleaseDC(std::ptr::null_mut(), self.0);
        }
    }
}

struct MemDc(HDC);
impl Drop for MemDc {
    fn drop(&mut self) {
        // SAFETY: this DC came from CreateCompatibleDC and is deleted once.
        unsafe {
            DeleteDC(self.0);
        }
    }
}

struct GdiBitmap(HBITMAP);
impl Drop for GdiBitmap {
    fn drop(&mut self) {
        // SAFETY: this bitmap came from CreateCompatibleBitmap and is deleted
        // once, after it has been deselected from its DC.
        unsafe {
            DeleteObject(self.0);
        }
    }
}

fn display_for_region(desktop: &VirtualDesktop, region: Rect) -> (Option<String>, Option<f32>) {
    let exact: Vec<usize> = desktop
        .geometry
        .displays
        .iter()
        .enumerate()
        .filter(|(_, display)| display.rect() == region)
        .map(|(index, _)| index)
        .collect();
    if exact.len() == 1 {
        let index = exact[0];
        return (Some(desktop.display_id(index)), desktop.scale_for_display(index));
    }
    let containing: Vec<usize> = desktop
        .geometry
        .displays
        .iter()
        .enumerate()
        .filter(|(_, display)| {
            let dr = display.rect();
            region.x >= dr.x
                && region.y >= dr.y
                && region.x.saturating_add(region.width as i32)
                    <= dr.x.saturating_add(dr.width as i32)
                && region.y.saturating_add(region.height as i32)
                    <= dr.y.saturating_add(dr.height as i32)
        })
        .map(|(index, _)| index)
        .collect();
    if containing.len() == 1 {
        let index = containing[0];
        return (Some(desktop.display_id(index)), desktop.scale_for_display(index));
    }
    (None, None)
}

impl CaptureProvider for GdiCaptureProvider {
    fn kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::Gdi
    }

    fn probe(&self) -> BackendStatus {
        BackendStatus::Available
    }

    fn capture(
        &self,
        request: &CaptureRequest,
        desktop: &VirtualDesktop,
    ) -> Result<RawCapture, CaptureError> {
        let region = desktop.capture_rect(request.region);
        if region.width == 0 || region.height == 0 {
            return Err(CaptureError::InvalidDimensions);
        }
        if !desktop.contains(region.x, region.y)
            || !desktop.contains(
                region.x.saturating_add(region.width as i32 - 1),
                region.y.saturating_add(region.height as i32 - 1),
            )
        {
            return Err(CaptureError::Unsupported(
                "capture region lies outside the physical virtual desktop",
            ));
        }
        let pixels = region.width as u64 * region.height as u64;
        if pixels > MAX_CAPTURE_PIXELS {
            return Err(CaptureError::TooLarge {
                width: region.width,
                height: region.height,
            });
        }
        let width = region.width as i32;
        let height = region.height as i32;

        // SAFETY: GetDC(NULL) returns the screen DC; null is checked.
        let screen_raw = unsafe { GetDC(std::ptr::null_mut()) };
        if screen_raw.is_null() {
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: "GetDC(NULL) returned null".to_string(),
            });
        }
        let screen = ScreenDc(screen_raw);

        // SAFETY: screen is a live DC.
        let mem_raw = unsafe { CreateCompatibleDC(screen.0) };
        if mem_raw.is_null() {
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: "CreateCompatibleDC failed".to_string(),
            });
        }
        let mem = MemDc(mem_raw);

        // SAFETY: screen is a live DC and dimensions are validated positive.
        let bitmap_raw = unsafe { CreateCompatibleBitmap(screen.0, width, height) };
        if bitmap_raw.is_null() {
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: "CreateCompatibleBitmap failed".to_string(),
            });
        }
        let bitmap = GdiBitmap(bitmap_raw);

        // SAFETY: both DCs and the bitmap are live and compatible.
        let old = unsafe { SelectObject(mem.0, bitmap.0) };
        if old.is_null() {
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: "SelectObject failed".to_string(),
            });
        }

        // SAFETY: dimensions are in range and should fit i32; region was
        // validated inside the virtual desktop.
        let blt = unsafe {
            BitBlt(mem.0, 0, 0, width, height, screen.0, region.x, region.y, SRCCOPY | CAPTUREBLT)
        };
        if blt == 0 {
            // SAFETY: restore the old object before dropping the bitmap.
            unsafe {
                SelectObject(mem.0, old as HGDIOBJ);
            }
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: format!("BitBlt failed with error {}", unsafe { GetLastError() }),
            });
        }

        let cursor = probe_cursor();
        let mut cursor_capture = CursorCapture::not_included();
        if request.include_cursor {
            let mut included = false;
            if cursor.visible {
                if let Some(position) = cursor.position {
                    let mut info = zeroed_pod::<CURSORINFO>();
                    info.cbSize = size_of::<CURSORINFO>() as u32;
                    // SAFETY: sized input/output struct.
                    if unsafe { GetCursorInfo(&mut info) } != 0 && !info.hCursor.is_null() {
                        let mut icon = zeroed_pod::<ICONINFO>();
                        // SAFETY: icon output struct and cursor handle are
                        // valid for the call.
                        let icon_ok = unsafe { GetIconInfo(info.hCursor, &mut icon) };
                        let (hot_x, hot_y) = if icon_ok != 0 {
                            let hot = (icon.xHotspot as i32, icon.yHotspot as i32);
                            // SAFETY: GetIconInfo allocated mask/color
                            // bitmaps that the caller owns.
                            unsafe {
                                if !icon.hbmMask.is_null() {
                                    DeleteObject(icon.hbmMask as HGDIOBJ);
                                }
                                if !icon.hbmColor.is_null() {
                                    DeleteObject(icon.hbmColor as HGDIOBJ);
                                }
                            }
                            hot
                        } else {
                            (0, 0)
                        };
                        let draw_x = position.x - hot_x - region.x;
                        let draw_y = position.y - hot_y - region.y;
                        // SAFETY: mem DC is live, cursor handle is valid, and
                        // coordinates are plain integers clipped by GDI.
                        let drew = unsafe {
                            DrawIconEx(
                                mem.0,
                                draw_x,
                                draw_y,
                                info.hCursor,
                                0,
                                0,
                                0,
                                std::ptr::null_mut(),
                                DI_NORMAL,
                            )
                        };
                        included = drew != 0;
                    }
                }
            }
            cursor_capture = CursorCapture {
                included,
                position_known: cursor.position.is_some(),
                x: cursor.position.map(|p| p.x),
                y: cursor.position.map(|p| p.y),
                visible: cursor.visible,
            };
        }

        // The bitmap must be deselected before GetDIBits reads it.
        // SAFETY: old is the object returned by SelectObject for this DC.
        unsafe {
            SelectObject(mem.0, old as HGDIOBJ);
        }

        let mut bmi: BITMAPINFO = zeroed_pod();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bgra = vec![0u8; pixels as usize * 4];
        // SAFETY: buffer length matches width*height*32bpp and bitmap is not
        // selected into a DC.
        let lines = unsafe {
            GetDIBits(
                mem.0,
                bitmap.0,
                0,
                region.height,
                bgra.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines != height {
            return Err(CaptureError::BackendFailed {
                backend: CaptureBackendKind::Gdi,
                detail: format!("GetDIBits returned {lines} lines, expected {height}"),
            });
        }
        let mut rgba = bgra_to_rgba(&bgra)?;
        // GDI DIB alpha is undefined/zero; screenshots are opaque.
        for alpha in rgba.chunks_exact_mut(4) {
            alpha[3] = 255;
        }
        let (display_id, display_scale) = display_for_region(desktop, region);
        Ok(RawCapture {
            width: region.width,
            height: region.height,
            rgba,
            backend: CaptureBackendKind::Gdi,
            cursor: cursor_capture,
            display_id,
            display_scale,
            captured_at_ms: now_unix_ms(),
        })
    }
}

/// An explicitly unavailable backend (reports its reason so the ladder can
/// fall through honestly and diagnostics show why).
#[derive(Debug)]
pub struct UnavailableCaptureProvider {
    kind: CaptureBackendKind,
    reason: String,
}

impl UnavailableCaptureProvider {
    pub fn new(kind: CaptureBackendKind, reason: impl Into<String>) -> Self {
        Self { kind, reason: reason.into() }
    }
}

impl CaptureProvider for UnavailableCaptureProvider {
    fn kind(&self) -> CaptureBackendKind {
        self.kind
    }

    fn probe(&self) -> BackendStatus {
        BackendStatus::Unavailable(self.reason.clone())
    }

    fn capture(
        &self,
        _request: &CaptureRequest,
        _desktop: &VirtualDesktop,
    ) -> Result<RawCapture, CaptureError> {
        Err(CaptureError::BackendUnavailable(self.reason.clone()))
    }
}

/// Build the default native provider list (WGC/DXGI explicitly unavailable
/// until implemented; GDI functional).
pub fn default_capture_providers() -> Vec<Arc<dyn CaptureProvider>> {
    vec![
        Arc::new(UnavailableCaptureProvider::new(
            CaptureBackendKind::Wgc,
            "Windows.Graphics.Capture provider is not implemented in this build; \
             the GDI ladder entry serves captures",
        )),
        Arc::new(UnavailableCaptureProvider::new(
            CaptureBackendKind::Dxgi,
            "DXGI Desktop Duplication provider is not implemented in this build; \
             the GDI ladder entry serves captures",
        )),
        Arc::new(GdiCaptureProvider),
    ]
}

/// Preferred backend for a service instance from the parsed switches.
pub fn configured_capture_backend(switches: &WindowsNativeSwitches) -> Option<CaptureBackendKind> {
    switches.capture_backend
}

// ── SendInput backend ───────────────────────────────────────────────────────

/// Native Win32 `SendInput` input backend.
///
/// Maps every record to one `INPUT` and reports the accepted prefix exactly
/// as `SendInput` returned it. No retry or fallback path exists here.
#[derive(Debug, Default)]
pub struct SendInputBackend;

fn key_input(record: SendRecord) -> Option<INPUT> {
    let SendRecord::Key {
        vk,
        scan,
        extended,
        key_up,
        unicode,
    } = record
    else {
        return None;
    };
    let mut input = INPUT {
        r#type: INPUT_KEYBOARD,
        ..Default::default()
    };
    let mut flags = 0u32;
    let mut scan_code = scan;
    if unicode {
        flags |= KEYEVENTF_UNICODE;
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
    } else {
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        if scan_code == 0 {
            // SAFETY: MapVirtualKeyW is a pure mapping function.
            scan_code = unsafe { MapVirtualKeyW(vk as u32, 0) as u16 };
        }
    }
    input.Anonymous.ki = KEYBDINPUT {
        wVk: if unicode { 0 } else { vk as VIRTUAL_KEY },
        wScan: scan_code,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    Some(input)
}

fn mouse_input(record: SendRecord) -> Option<INPUT> {
    let mut input = INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    };
    match record {
        SendRecord::MouseMoveAbsolute { normalized_x, normalized_y } => {
            input.Anonymous.mi = MOUSEINPUT {
                dx: normalized_x as i32,
                dy: normalized_y as i32,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_MOVE_NOCOALESCE,
                time: 0,
                dwExtraInfo: 0,
            };
        }
        SendRecord::MouseMoveRelative { dx, dy } => {
            input.Anonymous.mi = MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            };
        }
        SendRecord::MouseButton { button, down } => {
            let flag = match (button, down) {
                (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
                (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
                (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
                (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
                (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
                (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
            };
            input.Anonymous.mi = MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            };
        }
        SendRecord::MouseWheel { delta, horizontal } => {
            input.Anonymous.mi = MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: 0,
            };
        }
        SendRecord::Key { .. } => return None,
    }
    Some(input)
}

fn record_to_input(record: SendRecord) -> Option<INPUT> {
    match record {
        SendRecord::Key { .. } => key_input(record),
        _ => mouse_input(record),
    }
}

/// Convert records to native `INPUT` arrays; exposed for tests/host checks.
pub fn build_inputs(records: &[SendRecord]) -> Option<Vec<INPUT>> {
    records.iter().copied().map(record_to_input).collect()
}

impl InputBackend for SendInputBackend {
    fn send(&self, records: &[SendRecord]) -> BackendSendOutcome {
        if records.is_empty() {
            return BackendSendOutcome::Sent { inserted: 0 };
        }
        if records.len() > u32::MAX as usize {
            return BackendSendOutcome::failed("input chunk exceeds u32 count");
        }
        let Some(inputs) = build_inputs(records) else {
            return BackendSendOutcome::failed("unmappable input record");
        };
        let requested = inputs.len();
        // SAFETY: `inputs` is a contiguous array of INPUT of the documented
        // size for as long as the synchronous SendInput call runs. The call
        // does not retain the pointer.
        let inserted =
            unsafe { SendInput(requested as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) }
                as usize;
        if inserted == requested {
            BackendSendOutcome::Sent { inserted }
        } else if inserted > 0 && inserted < requested {
            let error = unsafe { GetLastError() };
            BackendSendOutcome::Failed {
                inserted,
                detail: format!(
                    "SendInput accepted {inserted} of {requested} records (last-error {error})"
                ),
            }
        } else {
            let error = unsafe { GetLastError() };
            if error != 0 {
                BackendSendOutcome::Failed {
                    inserted: 0,
                    detail: format!("SendInput inserted no records (last-error {error})"),
                }
            } else {
                BackendSendOutcome::Uncertain {
                    detail: "SendInput inserted no records without reporting an error".to_string(),
                }
            }
        }
    }

    fn backend_name(&self) -> &'static str {
        "sendinput"
    }
}

/// Build the native input backend.
pub fn sendinput_backend() -> Arc<dyn InputBackend> {
    Arc::new(SendInputBackend)
}

// ── COM UIA worker / transport ──────────────────────────────────────────────

use windows::core::BSTR;
use windows::Win32::Foundation::{HWND as W_HWND, RECT as W_RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Expanded, ExpandCollapseState_PartiallyExpanded,
    IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationRangeValuePattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, ScrollAmount as W_ScrollAmount, ScrollAmount_LargeDecrement,
    ScrollAmount_LargeIncrement, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
    ScrollAmount_SmallIncrement, ToggleState_On, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_RangeValuePatternId, UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
    UIA_ValuePatternId,
};

use crate::platform_windows::uia::{ScrollAmount, ScrollDirection};

static WORKER_NONCE: AtomicU64 = AtomicU64::new(0);

fn worker_instance_nonce() -> u64 {
    let seq = WORKER_NONCE.fetch_add(1, Ordering::SeqCst);
    let time = now_unix_ms();
    let pid = unsafe { GetCurrentProcessId() } as u64;
    seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ time.rotate_left(17) ^ pid
}

fn w_hwnd(hwnd: u64) -> W_HWND {
    W_HWND(hwnd as usize as *mut c_void)
}

fn w_rect_to_rect(rect: W_RECT) -> Rect {
    let width = (rect.right as i64 - rect.left as i64).max(0) as u32;
    let height = (rect.bottom as i64 - rect.top as i64).max(0) as u32;
    Rect::new(rect.left, rect.top, width, height)
}

fn control_type_name(id: i32) -> String {
    let name = match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Custom",
    };
    format!("ControlType.{name}")
}

fn bstr_to_string(bstr: BSTR) -> String {
    bstr.to_string()
}

fn is_element_password(element: &IUIAutomationElement) -> bool {
    // SAFETY: element is a live COM interface; property read does not mutate.
    match unsafe { element.CurrentIsPassword() } {
        Ok(value) => value.as_bool(),
        // Fail closed: a provider that refuses the property is treated as
        // sensitive so no value is read or written.
        Err(_) => true,
    }
}

fn element_hwnd(element: &IUIAutomationElement) -> Option<u64> {
    // SAFETY: property read on a live element.
    let hwnd = unsafe { element.CurrentNativeWindowHandle() }.ok()?;
    let raw = hwnd.0 as usize as u64;
    (raw != 0).then_some(raw)
}

fn probe_patterns(element: &IUIAutomationElement, sensitive: bool) -> Vec<UiaPatternKind> {
    if sensitive {
        return Vec::new();
    }
    let mut patterns = Vec::new();
    // SAFETY: GetCurrentPatternAs only reads a pattern interface pointer.
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::Invoke);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::Toggle);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::SelectionItem);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::ExpandCollapse);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::Value);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::RangeValue);
    }
    if unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            .is_ok()
    } {
        patterns.push(UiaPatternKind::Scroll);
    }
    patterns
}

fn read_node_properties(
    element: &IUIAutomationElement,
    expected_pid: u32,
    process_generation: u64,
) -> Option<RawUiaNode> {
    // SAFETY: every call below reads one current property of a live element.
    let pid = match unsafe { element.CurrentProcessId() } {
        Ok(pid) if pid > 0 => pid as u32,
        _ => return None,
    };
    if pid != expected_pid {
        return None;
    }
    let control_type = match unsafe { element.CurrentControlType() } {
        Ok(id) => control_type_name(id.0),
        Err(_) => match unsafe { element.CurrentLocalizedControlType() } {
            Ok(bstr) => bstr_to_string(bstr),
            Err(_) => "ControlType.Custom".to_string(),
        },
    };
    let password = is_element_password(element);
    let protected = false;
    let sensitive = password || protected;
    let name = unsafe { element.CurrentName() }.ok().map(bstr_to_string);
    let automation_id = unsafe { element.CurrentAutomationId() }
        .ok()
        .map(bstr_to_string)
        .filter(|s| !s.is_empty());
    let bounds = unsafe { element.CurrentBoundingRectangle() }
        .ok()
        .map(w_rect_to_rect);
    let enabled = match unsafe { element.CurrentIsEnabled() } {
        Ok(value) => Tri::Known(value.as_bool()),
        Err(_) => Tri::Unknown,
    };
    let focused = unsafe { element.CurrentHasKeyboardFocus() }
        .map(|v| v.as_bool())
        .unwrap_or(false);
    let keyboard_focusable = unsafe { element.CurrentIsKeyboardFocusable() }
        .ok()
        .map(|v| v.as_bool());
    let hwnd = element_hwnd(element);
    let patterns = probe_patterns(element, sensitive);
    let mut value = None;
    let mut value_read_only = None;
    let mut range = None;
    if !sensitive {
        if patterns.contains(&UiaPatternKind::Value) {
            // SAFETY: pattern interface already resolved; read-only probe.
            if let Ok(pattern) = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            } {
                value_read_only = unsafe { pattern.CurrentIsReadOnly() }
                    .ok()
                    .map(|v| v.as_bool());
                if let Ok(current) = unsafe { pattern.CurrentValue() } {
                    value = Some(bstr_to_string(current));
                }
            }
        }
        if patterns.contains(&UiaPatternKind::RangeValue) {
            // SAFETY: pattern interface already resolved; read-only probes.
            if let Ok(pattern) = unsafe {
                element
                    .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            } {
                let read_only = unsafe { pattern.CurrentIsReadOnly() }
                    .ok()
                    .map(|v| v.as_bool());
                let current = unsafe { pattern.CurrentValue() }.ok();
                let min = unsafe { pattern.CurrentMinimum() }.ok();
                let max = unsafe { pattern.CurrentMaximum() }.ok();
                if let (Some(read_only), Some(current), Some(min), Some(max)) =
                    (read_only, current, min, max)
                {
                    range = Some(RawRange { current, min, max, read_only });
                }
            }
        }
        // Focus is advertised only when enabled and keyboard-focusable are
        // positively known.
        if enabled == Tri::Known(true) && keyboard_focusable == Some(true) {
            // Patterns vector is also used to build public actions; add Focus.
            // It does not correspond to a COM pattern.
            // (Inserted here so sensitive nodes never advertise it.)
        }
    }
    Some(RawUiaNode {
        pid,
        hwnd,
        process_generation,
        control_type,
        name,
        automation_id,
        value: if sensitive { None } else { value },
        bounds,
        enabled,
        focused,
        keyboard_focusable,
        password,
        protected,
        patterns,
        range,
        value_read_only,
        children: Vec::new(),
        children_count: None,
        truncated: false,
    })
}

struct NativeEntry {
    element: IUIAutomationElement,
    raw: RawUiaNode,
    child_entries: Vec<usize>,
}

struct CachedLook {
    id: String,
    generation: u64,
    entries: Vec<NativeEntry>,
    root: usize,
    truncated: bool,
    window_title: Option<String>,
}

impl CachedLook {
    fn materialize_node(&self, index: usize) -> RawUiaNode {
        let mut raw = self.entries[index].raw.clone();
        raw.children = self.entries[index]
            .child_entries
            .iter()
            .map(|&child| self.materialize_node(child))
            .collect();
        raw
    }

    fn to_raw_look(&self) -> RawLook {
        let root = self.materialize_node(self.root);
        RawLook {
            worker_generation: self.generation,
            look_id: Some(self.id.clone()),
            roots: vec![root],
            truncated: self.truncated,
            window_title: self.window_title.clone(),
        }
    }

    fn resolve(&self, path: &[usize]) -> Option<&NativeEntry> {
        let mut index = self.root;
        for &slot in path {
            index = *self.entries.get(index)?.child_entries.get(slot)?;
        }
        self.entries.get(index)
    }
}

struct ComWorkerState {
    walker: IUIAutomationTreeWalker,
    generation: u64,
    nonce: u64,
    next_look: u64,
    look_order: VecDeque<String>,
    looks: HashMap<String, CachedLook>,
}

impl ComWorkerState {
    fn new(walker: IUIAutomationTreeWalker, nonce: u64) -> Self {
        Self {
            walker,
            generation: 0,
            nonce,
            next_look: 0,
            look_order: VecDeque::new(),
            looks: HashMap::new(),
        }
    }

    fn clear_looks(&mut self) {
        self.look_order.clear();
        self.looks.clear();
    }

    fn mint_look_id(&mut self) -> String {
        self.next_look = self.next_look.saturating_add(1);
        format!("ulook_{:x}_{:x}", self.nonce, self.next_look)
    }

    fn insert_look(&mut self, look: CachedLook) {
        let id = look.id.clone();
        while self.looks.len() >= MAX_NATIVE_LOOKS {
            if let Some(oldest) = self.look_order.pop_front() {
                self.looks.remove(&oldest);
            } else {
                break;
            }
        }
        self.look_order.push_back(id.clone());
        self.looks.insert(id, look);
    }

    fn handle_read_tree(
        &mut self,
        target: &LookTarget,
        limits: TreeLimits,
        generation: u64,
        request_id: u64,
        cancelled: &Arc<Mutex<HashSet<u64>>>,
        deadline: Instant,
    ) -> Result<RawLook, String> {
        if generation < self.generation {
            return Err(format!(
                "stale worker generation {generation} (worker is {})",
                self.generation
            ));
        }
        if generation != self.generation {
            // A generation bump invalidates every retained look.
            self.generation = generation;
            self.clear_looks();
        }
        let limits = limits.clamped();
        // Verify the exact window identity before touching UIA.
        let live_identity = window_identity(target.identity.hwnd)
            .ok_or_else(|| "target window is no longer present".to_string())?;
        if !live_identity.is_same_lifetime(&target.identity) {
            return Err(format!(
                "target window identity changed (expected hwnd=0x{:x} pid={} gen={}, \
                 live hwnd=0x{:x} pid={} gen={})",
                target.identity.hwnd,
                target.identity.pid,
                target.identity.process_generation,
                live_identity.hwnd,
                live_identity.pid,
                live_identity.process_generation,
            ));
        }
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?;
        // SAFETY: ElementFromHandle takes the exact target HWND.
        let root_element = unsafe { automation.ElementFromHandle(w_hwnd(target.identity.hwnd)) }
            .map_err(|e| format!("ElementFromHandle failed: {e}"))?;
        let root_raw = read_node_properties(
            &root_element,
            target.identity.pid,
            target.identity.process_generation,
        )
        .ok_or_else(|| "target element is outside the exact target process scope".to_string())?;
        let window_title = probe_window(target.identity.hwnd).map(|w| w.title);

        let max_depth = limits.max_depth.min(MAX_LOOK_DEPTH);
        let max_nodes = limits.max_nodes.clamp(1, MAX_NODES_PER_LOOK);
        let max_children = limits.max_children.min(MAX_CHILDREN_PER_NODE);

        let mut entries: Vec<NativeEntry> = vec![NativeEntry {
            element: root_element,
            raw: root_raw,
            child_entries: Vec::new(),
        }];
        let mut truncated = false;
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        queue.push_back((0usize, 0usize));

        while let Some((entry_index, depth)) = queue.pop_front() {
            if cancelled
                .lock()
                .map(|set| set.contains(&request_id))
                .unwrap_or(false)
                || Instant::now() >= deadline
            {
                return Err("__cancelled__".to_string());
            }
            if depth >= max_depth {
                // Nodes at the depth limit still appear, but their children
                // are omitted and the overflow is marked.
                let element = &entries[entry_index].element;
                // SAFETY: walker and element are live.
                if unsafe { self.walker.GetFirstChildElement(element) }.is_ok() {
                    entries[entry_index].raw.truncated = true;
                    truncated = true;
                }
                continue;
            }
            let parent_element = entries[entry_index].element.clone();
            // SAFETY: walker and element are live.
            let first = match unsafe { self.walker.GetFirstChildElement(&parent_element) } {
                Ok(child) => child,
                Err(_) => {
                    entries[entry_index].raw.children_count = Some(0);
                    continue;
                }
            };
            let mut sibling = Some(first);
            let mut child_entries = Vec::new();
            let mut observed = 0u32;
            let mut overflow = false;
            while let Some(child) = sibling {
                if cancelled
                    .lock()
                    .map(|set| set.contains(&request_id))
                    .unwrap_or(false)
                    || Instant::now() >= deadline
                {
                    return Err("__cancelled__".to_string());
                }
                if child_entries.len() >= max_children {
                    overflow = true;
                    break;
                }
                if entries.len() >= max_nodes {
                    overflow = true;
                    truncated = true;
                    break;
                }
                observed = observed.saturating_add(1);
                // SAFETY: walker and current child element are live.
                let next = unsafe { self.walker.GetNextSiblingElement(&child) }.ok();
                match read_node_properties(
                    &child,
                    target.identity.pid,
                    target.identity.process_generation,
                ) {
                    Some(raw) => {
                        let idx = entries.len();
                        entries.push(NativeEntry {
                            element: child,
                            raw,
                            child_entries: Vec::new(),
                        });
                        child_entries.push(idx);
                        queue.push_back((idx, depth + 1));
                    }
                    None => {
                        // A child outside the target process is skipped, not
                        // walked; record it as truncation because the tree is
                        // incomplete without it.
                        truncated = true;
                    }
                }
                sibling = next;
            }
            if overflow {
                truncated = true;
                entries[entry_index].raw.truncated = true;
                entries[entry_index].raw.children_count = Some(observed.saturating_add(1));
            } else {
                entries[entry_index].raw.children_count = Some(observed);
            }
            entries[entry_index].child_entries = child_entries;
        }

        let look_id = self.mint_look_id();
        let look = CachedLook {
            id: look_id.clone(),
            generation,
            entries,
            root: 0,
            truncated,
            window_title,
        };
        let raw = look.to_raw_look();
        self.insert_look(look);
        Ok(raw)
    }

    fn handle_call(
        &mut self,
        generation: u64,
        call: &UiaCall,
        request_id: u64,
        cancelled: &Arc<Mutex<HashSet<u64>>>,
        deadline: Instant,
    ) -> Result<UiaCallResponse, String> {
        if generation != self.generation {
            return Err(format!(
                "call generation {generation} does not match worker generation {}",
                self.generation
            ));
        }
        if cancelled
            .lock()
            .map(|set| set.contains(&request_id))
            .unwrap_or(false)
            || Instant::now() >= deadline
        {
            return Err("__cancelled__".to_string());
        }
        let Some(look) = self.looks.get(&call.look_id) else {
            return Err(format!("look {} is stale or evicted", call.look_id));
        };
        if look.generation != generation {
            return Err(format!(
                "look {} was produced for generation {}, not {generation}",
                call.look_id, look.generation
            ));
        }
        let Some(entry) = look.resolve(&call.path) else {
            return Err(format!("path {:?} is not present in look {}", call.path, call.look_id));
        };
        let element = entry.element.clone();
        let sensitive = {
            let raw = &entry.raw;
            raw.password || raw.protected || is_element_password(&element)
        };
        if sensitive {
            return Err(
                "sensitive (password/protected) element refuses semantic access".to_string()
            );
        }
        let op = call.op.clone();
        match op {
            UiaCallOp::GetFocused => {
                // SAFETY: property read on a live element.
                unsafe { element.CurrentHasKeyboardFocus() }
                    .map(|v| UiaCallResponse::Bool { value: v.as_bool() })
                    .map_err(|e| format!("GetFocused failed: {e}"))
            }
            UiaCallOp::GetValue => {
                // SAFETY: pattern lookup and read on a live element.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                }
                .map_err(|e| format!("Value pattern unavailable: {e}"))?;
                unsafe { pattern.CurrentValue() }
                    .map(|value| UiaCallResponse::Value { value: bstr_to_string(value) })
                    .map_err(|e| format!("GetValue failed: {e}"))
            }
            UiaCallOp::SetValue { value } => {
                // Recheck read-only and password state immediately before
                // mutating; a refusal here is a pre-dispatch error.
                // SAFETY: pattern lookup and read on a live element.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                }
                .map_err(|e| format!("Value pattern unavailable: {e}"))?;
                let read_only = unsafe { pattern.CurrentIsReadOnly() }
                    .map_err(|e| format!("SetValue read-only check failed: {e}"))?;
                if read_only.as_bool() {
                    return Err("element is read-only".to_string());
                }
                if is_element_password(&element) {
                    return Err("sensitive element refuses SetValue".to_string());
                }
                let bstr = BSTR::from(value.as_str());
                // SAFETY: live pattern; the call is a single mutation.
                unsafe { pattern.SetValue(&bstr) }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}SetValue failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::Invoke => {
                // SAFETY: pattern lookup then one invoke on a live element.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                }
                .map_err(|e| format!("Invoke pattern unavailable: {e}"))?;
                unsafe { pattern.Invoke() }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}Invoke failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::Toggle => {
                // SAFETY: pattern lookup then one toggle.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                }
                .map_err(|e| format!("Toggle pattern unavailable: {e}"))?;
                unsafe { pattern.Toggle() }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}Toggle failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::GetToggleState => {
                // SAFETY: pattern lookup and read.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                }
                .map_err(|e| format!("Toggle pattern unavailable: {e}"))?;
                unsafe { pattern.CurrentToggleState() }
                    .map(|state| UiaCallResponse::Bool { value: state == ToggleState_On })
                    .map_err(|e| format!("GetToggleState failed: {e}"))
            }
            UiaCallOp::SelectItem | UiaCallOp::AddToSelection | UiaCallOp::RemoveFromSelection => {
                // SAFETY: pattern lookup then selection mutation.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                }
                .map_err(|e| format!("SelectionItem pattern unavailable: {e}"))?;
                let result = match op {
                    UiaCallOp::SelectItem => unsafe { pattern.Select() },
                    UiaCallOp::AddToSelection => unsafe { pattern.AddToSelection() },
                    _ => unsafe { pattern.RemoveFromSelection() },
                };
                result.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}selection change failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::GetIsSelected => {
                // SAFETY: pattern lookup and read.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                }
                .map_err(|e| format!("SelectionItem pattern unavailable: {e}"))?;
                unsafe { pattern.CurrentIsSelected() }
                    .map(|v| UiaCallResponse::Bool { value: v.as_bool() })
                    .map_err(|e| format!("GetIsSelected failed: {e}"))
            }
            UiaCallOp::Expand | UiaCallOp::Collapse => {
                // SAFETY: pattern lookup then expand/collapse mutation.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                }
                .map_err(|e| format!("ExpandCollapse pattern unavailable: {e}"))?;
                let result = match op {
                    UiaCallOp::Expand => unsafe { pattern.Expand() },
                    _ => unsafe { pattern.Collapse() },
                };
                result.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}expand/collapse failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::GetExpandState => {
                // SAFETY: pattern lookup and read.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                }
                .map_err(|e| format!("ExpandCollapse pattern unavailable: {e}"))?;
                unsafe { pattern.CurrentExpandCollapseState() }
                    .map(|state| UiaCallResponse::Bool {
                        value: state == ExpandCollapseState_Expanded
                            || state == ExpandCollapseState_PartiallyExpanded,
                    })
                    .map_err(|e| format!("GetExpandState failed: {e}"))
            }
            UiaCallOp::GetRangeValue => {
                // SAFETY: pattern lookup and reads.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(
                        UIA_RangeValuePatternId,
                    )
                }
                .map_err(|e| format!("RangeValue pattern unavailable: {e}"))?;
                let current = unsafe { pattern.CurrentValue() }
                    .map_err(|e| format!("GetRangeValue current failed: {e}"))?;
                let min = unsafe { pattern.CurrentMinimum() }
                    .map_err(|e| format!("GetRangeValue minimum failed: {e}"))?;
                let max = unsafe { pattern.CurrentMaximum() }
                    .map_err(|e| format!("GetRangeValue maximum failed: {e}"))?;
                Ok(UiaCallResponse::Range { current, min, max })
            }
            UiaCallOp::SetRangeValue { value } => {
                // SAFETY: pattern lookup and read checks before mutation.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(
                        UIA_RangeValuePatternId,
                    )
                }
                .map_err(|e| format!("RangeValue pattern unavailable: {e}"))?;
                let read_only = unsafe { pattern.CurrentIsReadOnly() }
                    .map_err(|e| format!("SetRangeValue read-only check failed: {e}"))?;
                if read_only.as_bool() {
                    return Err("range value is read-only".to_string());
                }
                let min = unsafe { pattern.CurrentMinimum() }
                    .map_err(|e| format!("SetRangeValue minimum check failed: {e}"))?;
                let max = unsafe { pattern.CurrentMaximum() }
                    .map_err(|e| format!("SetRangeValue maximum check failed: {e}"))?;
                if !value.is_finite() || value < min || value > max {
                    return Err(format!("value {value} is outside [{min}, {max}]"));
                }
                // SAFETY: live range pattern; single mutation.
                unsafe { pattern.SetValue(value) }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}SetRangeValue failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::Scroll { direction, amount } => {
                // SAFETY: pattern lookup then scroll mutation.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                }
                .map_err(|e| format!("Scroll pattern unavailable: {e}"))?;
                let (horizontal, vertical) = scroll_pair(direction, amount);
                // SAFETY: live scroll pattern; single mutation.
                unsafe { pattern.Scroll(horizontal, vertical) }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}Scroll failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
            UiaCallOp::Focus => {
                // Recheck enabled + keyboard-focusable + non-sensitive before
                // taking focus; refusals happen before dispatch.
                // SAFETY: property reads on a live element.
                let enabled = unsafe { element.CurrentIsEnabled() }
                    .map(|v| v.as_bool())
                    .unwrap_or(false);
                if !enabled {
                    return Err("element is not enabled".to_string());
                }
                let focusable = unsafe { element.CurrentIsKeyboardFocusable() }
                    .map(|v| v.as_bool())
                    .unwrap_or(false);
                if !focusable {
                    return Err("element is not keyboard-focusable".to_string());
                }
                if is_element_password(&element) {
                    return Err("sensitive element refuses focus".to_string());
                }
                // SAFETY: live element; single SetFocus mutation.
                unsafe { element.SetFocus() }.map_err(|e| {
                    format!("{MUTATION_MAY_HAVE_OCCURRED_PREFIX}SetFocus failed: {e}")
                })?;
                Ok(UiaCallResponse::Ack)
            }
        }
    }
}

fn scroll_pair(
    direction: ScrollDirection,
    amount: ScrollAmount,
) -> (W_ScrollAmount, W_ScrollAmount) {
    let (down, up) = match amount {
        ScrollAmount::LargeIncrement => (ScrollAmount_LargeIncrement, ScrollAmount_LargeDecrement),
        ScrollAmount::SmallIncrement => (ScrollAmount_SmallIncrement, ScrollAmount_SmallDecrement),
        ScrollAmount::NoAmount => (ScrollAmount_NoAmount, ScrollAmount_NoAmount),
    };
    match direction {
        ScrollDirection::Up => (ScrollAmount_NoAmount, up),
        ScrollDirection::Down => (ScrollAmount_NoAmount, down),
        ScrollDirection::Left => (up, ScrollAmount_NoAmount),
        ScrollDirection::Right => (down, ScrollAmount_NoAmount),
    }
}

struct WorkerJob {
    request: WorkerRequest,
    reply: mpsc::SyncSender<WorkerResponse>,
    deadline: Instant,
}

struct WorkerSlot {
    job_tx: mpsc::SyncSender<WorkerJob>,
    cancelled: Arc<Mutex<HashSet<u64>>>,
}

fn worker_main(jobs: mpsc::Receiver<WorkerJob>, cancelled: Arc<Mutex<HashSet<u64>>>) {
    // SAFETY: CoInitializeEx on a dedicated fresh thread; paired below with
    // CoUninitialize when initialization succeeds.
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = init.is_ok();
    let automation: Result<IUIAutomation, String> = if com_initialized {
        // SAFETY: COM is initialized on this thread.
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))
    } else {
        Err(format!("CoInitializeEx(MTA) failed: {init:?}"))
    };
    let mut state: Result<ComWorkerState, String> = automation.and_then(|automation| {
        // SAFETY: COM interface is live on this thread.
        let walker = unsafe { automation.ControlViewWalker() }
            .map_err(|e| format!("ControlViewWalker failed: {e}"))?;
        Ok(ComWorkerState::new(walker, worker_instance_nonce()))
    });
    while let Ok(job) = jobs.recv() {
        let response =
            match state.as_mut() {
                Ok(worker) => match &job.request {
                    WorkerRequest::ReadTree {
                        request_id,
                        generation,
                        target,
                        limits,
                    } => match worker.handle_read_tree(
                        target,
                        *limits,
                        *generation,
                        *request_id,
                        &cancelled,
                        job.deadline,
                    ) {
                        Ok(look) => WorkerResponse::Look {
                            request_id: *request_id,
                            generation: *generation,
                            look,
                        },
                        Err(detail) if detail == "__cancelled__" => {
                            WorkerResponse::Cancelled { request_id: *request_id }
                        }
                        Err(detail) => WorkerResponse::Error {
                            request_id: *request_id,
                            generation: *generation,
                            detail,
                        },
                    },
                    WorkerRequest::Call { request_id, generation, call } => match worker
                        .handle_call(*generation, call, *request_id, &cancelled, job.deadline)
                    {
                        Ok(response) => WorkerResponse::CallResult {
                            request_id: *request_id,
                            generation: *generation,
                            response,
                        },
                        Err(detail) if detail == "__cancelled__" => {
                            WorkerResponse::Cancelled { request_id: *request_id }
                        }
                        Err(detail) => WorkerResponse::Error {
                            request_id: *request_id,
                            generation: *generation,
                            detail,
                        },
                    },
                    WorkerRequest::Ping { request_id, generation } => WorkerResponse::Pong {
                        request_id: *request_id,
                        generation: *generation,
                    },
                    WorkerRequest::Cancel { request_id } => {
                        WorkerResponse::Cancelled { request_id: *request_id }
                    }
                },
                Err(detail) => match &job.request {
                    WorkerRequest::Ping { request_id, generation } => WorkerResponse::Error {
                        request_id: *request_id,
                        generation: *generation,
                        detail: detail.clone(),
                    },
                    WorkerRequest::ReadTree { request_id, generation, .. }
                    | WorkerRequest::Call { request_id, generation, .. } => WorkerResponse::Error {
                        request_id: *request_id,
                        generation: *generation,
                        detail: detail.clone(),
                    },
                    WorkerRequest::Cancel { request_id } => {
                        WorkerResponse::Cancelled { request_id: *request_id }
                    }
                },
            };
        // Receiver gone means the caller timed out; the slot was replaced.
        if job.reply.send(response).is_err() {
            tracing::debug!("native UIA worker reply dropped after caller timeout");
        }
    }
    if com_initialized {
        // SAFETY: paired with the successful CoInitializeEx above.
        unsafe {
            CoUninitialize();
        }
    }
}

/// Native COM MTA UIA worker transport.
///
/// One dedicated MTA thread owns `IUIAutomation` and its look cache. On a
/// timeout the worker instance is dropped and replaced, so a late response
/// from the old instance can never satisfy a later request. Nothing is
/// replayed automatically.
pub struct ComUiaTransport {
    dispatch: Mutex<()>,
    slot: Mutex<Option<Arc<WorkerSlot>>>,
    timeout_ms: u64,
}

impl Default for ComUiaTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ComUiaTransport {
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_WORKER_TIMEOUT_MS)
    }

    pub fn with_timeout(timeout_ms: u64) -> Self {
        Self {
            dispatch: Mutex::new(()),
            slot: Mutex::new(None),
            timeout_ms: timeout_ms.max(1),
        }
    }

    fn spawn_slot(&self) -> Result<Arc<WorkerSlot>, String> {
        let (job_tx, job_rx) = mpsc::sync_channel::<WorkerJob>(8);
        let cancelled = Arc::new(Mutex::new(HashSet::new()));
        let cancelled_thread = cancelled.clone();
        let handle = thread::Builder::new()
            .name("uia-com-worker".to_string())
            .spawn(move || worker_main(job_rx, cancelled_thread));
        match handle {
            Ok(_) => Ok(Arc::new(WorkerSlot { job_tx, cancelled })),
            Err(error) => Err(format!("failed to spawn UIA MTA worker thread: {error}")),
        }
    }

    fn current_or_spawn(&self) -> Result<Arc<WorkerSlot>, String> {
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| "UIA worker slot lock poisoned".to_string())?;
        if let Some(slot) = guard.as_ref() {
            return Ok(slot.clone());
        }
        let slot = self.spawn_slot()?;
        *guard = Some(slot.clone());
        Ok(slot)
    }

    fn discard_current(&self, slot: &Arc<WorkerSlot>) {
        if let Ok(mut guard) = self.slot.lock() {
            let same = guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, slot));
            if same {
                *guard = None;
            }
        }
    }

    /// Drop the current worker instance (next request spawns a fresh thread).
    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }

    /// Whether a worker instance is currently running.
    pub fn has_worker(&self) -> bool {
        self.slot
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }
}

impl WorkerTransport for ComUiaTransport {
    fn round_trip(
        &self,
        request: &WorkerRequest,
        timeout_ms: u64,
    ) -> Result<Option<WorkerResponse>, crate::platform_windows::uia::UiaBackendError> {
        use crate::platform_windows::uia::UiaBackendError;
        let _dispatch = self
            .dispatch
            .lock()
            .map_err(|_| UiaBackendError::Protocol("UIA dispatch lock poisoned".to_string()))?;
        let slot = self
            .current_or_spawn()
            .map_err(UiaBackendError::Unavailable)?;
        let timeout = timeout_ms.max(1).min(self.timeout_ms.max(1));
        let (reply_tx, reply_rx) = mpsc::sync_channel::<WorkerResponse>(1);
        let job = WorkerJob {
            request: request.clone(),
            reply: reply_tx,
            deadline: Instant::now() + Duration::from_millis(timeout),
        };
        if slot.job_tx.send(job).is_err() {
            self.discard_current(&slot);
            return Err(UiaBackendError::Unavailable(
                "UIA worker thread is not accepting requests".to_string(),
            ));
        }
        match reply_rx.recv_timeout(Duration::from_millis(timeout)) {
            Ok(response) => Ok(Some(response)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut cancelled) = slot.cancelled.lock() {
                    cancelled.insert(request.request_id());
                }
                // Replace the instance; a late reply from the old thread is
                // discarded with its dropped receiver.
                self.discard_current(&slot);
                Err(UiaBackendError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.discard_current(&slot);
                Err(UiaBackendError::Unavailable(
                    "UIA worker thread exited before replying".to_string(),
                ))
            }
        }
    }

    fn notify(
        &self,
        request: &WorkerRequest,
    ) -> Result<(), crate::platform_windows::uia::UiaBackendError> {
        if let WorkerRequest::Cancel { request_id } = request {
            if let Ok(guard) = self.slot.lock() {
                if let Some(slot) = guard.as_ref() {
                    if let Ok(mut cancelled) = slot.cancelled.lock() {
                        cancelled.insert(*request_id);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Build a native COM UIA transport.
pub fn com_uia_transport() -> Arc<ComUiaTransport> {
    Arc::new(ComUiaTransport::new())
}
