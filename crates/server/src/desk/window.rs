//! The host's top-level windows and monitors, as the desk looks at them

use std::ffi::c_void;
use std::fmt;
use std::sync::LazyLock;

use serde::{Serialize, Serializer};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowLongW, GetWindowPlacement, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    PostMessageW, SEND_MESSAGE_TIMEOUT_FLAGS, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetWindowPos, ShowWindow, ShowWindowAsync,
    WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use crate::lossless::get_short_image_path;

/// A window handle as clients name it, which may be gone or never have been a window
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Window(pub u64);

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "0x{:x}", self.0)
    }
}

impl Serialize for Window {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl From<HWND> for Window {
    fn from(window: HWND) -> Self {
        Self(window.0 as usize as u64)
    }
}

impl From<Window> for HWND {
    fn from(window: Window) -> Self {
        HWND(window.0 as usize as *mut c_void)
    }
}

impl Window {
    pub const NONE: Self = Self(0);

    pub fn get_foreground() -> Self {
        unsafe { GetForegroundWindow() }.into()
    }

    pub fn exists(self) -> bool {
        unsafe { IsWindow(Some(self.into())) }.as_bool()
    }

    pub fn is_visible(self) -> bool {
        unsafe { IsWindowVisible(self.into()) }.as_bool()
    }

    pub fn is_minimized(self) -> bool {
        unsafe { IsIconic(self.into()) }.as_bool()
    }

    pub fn is_maximized(self) -> bool {
        unsafe { IsZoomed(self.into()) }.as_bool()
    }

    pub fn is_hung(self) -> bool {
        unsafe { IsHungAppWindow(self.into()) }.as_bool()
    }

    /// Why DWM doesn't show it (DWM_CLOAKED_*), 0 when it does
    pub fn get_cloak(self) -> u32 {
        let mut cloak = 0u32;
        let _ = unsafe {
            DwmGetWindowAttribute(self.into(), DWMWA_CLOAKED, (&raw mut cloak).cast(), 4)
        };
        cloak
    }

    pub fn is_cloaked(self) -> bool {
        self.get_cloak() != 0
    }

    pub fn get_owner(self) -> Option<Self> {
        unsafe { GetWindow(self.into(), GW_OWNER) }
            .ok()
            .map(Self::from)
    }

    pub fn get_style(self) -> WINDOW_STYLE {
        WINDOW_STYLE(unsafe { GetWindowLongW(self.into(), GWL_STYLE) } as u32)
    }

    pub fn get_ex_style(self) -> WINDOW_EX_STYLE {
        WINDOW_EX_STYLE(unsafe { GetWindowLongW(self.into(), GWL_EXSTYLE) } as u32)
    }

    pub fn get_dpi(self) -> u32 {
        unsafe { GetDpiForWindow(self.into()) }
    }

    pub fn get_class(self) -> String {
        let mut class = [0u16; 256];
        let length = unsafe { GetClassNameW(self.into(), &mut class) };
        String::from_utf16_lossy(&class[..length.max(0) as usize])
    }

    pub fn has_title(self) -> bool {
        unsafe { GetWindowTextLengthW(self.into()) > 0 }
    }

    pub fn get_title(self) -> String {
        let length = unsafe { GetWindowTextLengthW(self.into()) };
        if length <= 0 {
            return String::new();
        }
        let mut title = vec![0u16; length as usize + 1];
        let copied = unsafe { GetWindowTextW(self.into(), &mut title) };
        String::from_utf16_lossy(&title[..copied.max(0) as usize])
    }

    /// The IDs of its process and thread, 0 when it is gone
    pub fn get_process(self) -> (u32, u32) {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.into(), Some(&mut process)) };
        (process, thread)
    }

    pub fn is_ours(self) -> bool {
        self.get_process().0 == std::process::id()
    }

    /// With the invisible resize borders
    pub fn get_rect(self) -> Option<RECT> {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(self.into(), &mut rect) }.ok()?;
        Some(rect)
    }

    /// What is seen of it, without the invisible resize borders
    pub fn get_dwm_frame(self) -> Option<RECT> {
        let mut frame = RECT::default();
        unsafe {
            DwmGetWindowAttribute(
                self.into(),
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut frame).cast(),
                size_of::<RECT>() as u32,
            )
        }
        .ok()?;
        Some(frame)
    }

    /// Its frame, or its window rect without one; none when empty
    pub fn get_frame(self) -> Option<RECT> {
        self.get_dwm_frame()
            .or_else(|| self.get_rect())
            .filter(|frame| !is_empty(frame))
    }

    pub fn get_placement(self) -> Option<WINDOWPLACEMENT> {
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(self.into(), &mut placement) }.ok()?;
        Some(placement)
    }

    /// Where a minimized window comes back, on the virtual screen
    pub fn get_restored_rect(self) -> Option<RECT> {
        let mut rect = self.get_placement()?.rcNormalPosition;
        if !self.get_ex_style().contains(WS_EX_TOOLWINDOW) {
            let offset = get_workspace_offset();
            rect.left += offset.x;
            rect.right += offset.x;
            rect.top += offset.y;
            rect.bottom += offset.y;
        }
        Some(rect)
    }

    /// Whether it was visible before, as ShowWindow answers
    pub fn show(self, command: SHOW_WINDOW_CMD) -> bool {
        unsafe { ShowWindow(self.into(), command) }.as_bool()
    }

    pub fn show_async(self, command: SHOW_WINDOW_CMD) {
        let _ = unsafe { ShowWindowAsync(self.into(), command) };
    }

    pub fn set_position(
        self,
        after: Option<HWND>,
        [x, y, w, h]: [i32; 4],
        flags: SET_WINDOW_POS_FLAGS,
    ) -> bool {
        unsafe { SetWindowPos(self.into(), after, x, y, w, h, flags) }.is_ok()
    }

    pub fn post(self, message: u32, wparam: usize) -> bool {
        unsafe { PostMessageW(Some(self.into()), message, WPARAM(wparam), LPARAM(0)) }.is_ok()
    }

    /// The window's answer, none if it takes longer
    pub fn send(
        self,
        message: u32,
        wparam: usize,
        lparam: isize,
        timeout_ms: u32,
    ) -> Option<usize> {
        let mut answer = 0;
        let flags = SEND_MESSAGE_TIMEOUT_FLAGS(SMTO_ABORTIFHUNG.0 | SMTO_BLOCK.0);
        let sent = unsafe {
            SendMessageTimeoutW(
                self.into(),
                message,
                WPARAM(wparam),
                LPARAM(lparam),
                flags,
                timeout_ms,
                Some(&mut answer),
            )
        };
        (sent.0 != 0).then_some(answer)
    }

    /// For traces: "0x1234 [title] <class> of process.exe"
    pub fn describe(self) -> String {
        if !self.exists() {
            return format!("{self} (gone)");
        }
        format!(
            "{self} [{}] <{}> of {}{}{}",
            self.get_title(),
            self.get_class(),
            get_process_name(self.get_process().0),
            if self.is_visible() { "" } else { " (hidden)" },
            if self.is_minimized() {
                " (minimized)"
            } else {
                ""
            }
        )
    }
}

/// The process's executable file name, empty when unknown
pub fn get_process_name(pid: u32) -> String {
    let path = get_short_image_path(pid).unwrap_or_default();
    path.rsplit(['\\', '/']).next().unwrap_or_default().into()
}

pub fn get_width(rect: &RECT) -> i32 {
    rect.right - rect.left
}

pub fn get_height(rect: &RECT) -> i32 {
    rect.bottom - rect.top
}

pub fn is_empty(rect: &RECT) -> bool {
    rect.right <= rect.left || rect.bottom <= rect.top
}

pub fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
}

/// x, y, w, h
pub fn to_bounds(rect: &RECT) -> [i32; 4] {
    [rect.left, rect.top, get_width(rect), get_height(rect)]
}

pub struct Monitor {
    pub handle: HMONITOR,
    /// "\\.\DISPLAYn"
    pub device: String,
    pub rect: RECT,
    /// Without the taskbars and app bars
    pub work: RECT,
}

impl Monitor {
    pub fn get(handle: HMONITOR) -> Option<Self> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }.as_bool() {
            return None;
        }
        let device = info.szDevice.split(|c| *c == 0).next().unwrap_or_default();
        Some(Self {
            handle,
            device: String::from_utf16_lossy(device),
            rect: info.monitorInfo.rcMonitor,
            work: info.monitorInfo.rcWork,
        })
    }

    pub fn list() -> Vec<Self> {
        unsafe extern "system" fn add(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            monitors: LPARAM,
        ) -> BOOL {
            let monitors = unsafe { &mut *(monitors.0 as *mut Vec<HMONITOR>) };
            monitors.push(monitor);
            true.into()
        }
        let mut monitors = Vec::<HMONITOR>::new();
        let context = LPARAM((&raw mut monitors) as isize);
        let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), context) };
        monitors.into_iter().filter_map(Self::get).collect()
    }

    /// The attached monitor with the GDI device name
    pub fn find(device: &str) -> Option<Self> {
        Self::list()
            .into_iter()
            .find(|monitor| !device.is_empty() && monitor.device == device)
    }
}

pub fn get_primary_monitor() -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let _ = unsafe { GetMonitorInfoW(monitor, &mut info) };
    info
}

/// Window placements are in workspace coordinates: relative to the primary display's work area
pub fn get_workspace_offset() -> POINT {
    let info = get_primary_monitor();
    POINT {
        x: info.rcWork.left - info.rcMonitor.left,
        y: info.rcWork.top - info.rcMonitor.top,
    }
}

/// Windows 11 rounds top-level windows and popups by 8 DIP
pub static ROUNDS_CORNERS: LazyLock<bool> = LazyLock::new(|| {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    unsafe { RtlGetVersion(&mut version) }.is_ok()
        && (version.dwMajorVersion, version.dwBuildNumber) >= (10, 22000)
});
