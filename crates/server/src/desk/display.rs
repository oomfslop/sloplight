//! The private virtual displays of a desk, and the work area kept to what the client sees

use std::sync::mpsc;
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, SystemTime};

use log::{debug, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL, MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_RIGHT, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_POSCHANGED,
    APPBARDATA, SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
    KillTimer, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOZORDER, SetTimer, TranslateMessage, WM_APP, WM_QUIT, WM_TIMER, WM_USER,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{GUID, HSTRING, w};

use super::window::{Monitor, Window, get_height, get_width, to_bounds};
use crate::launch::get_stable_guid;
use crate::vdbackend::Driver;
use crate::{dhhost, sudovda, sunshine_vd, vdisplay, virtual_display};

#[derive(Clone, Copy, PartialEq)]
pub struct Mode {
    pub w: i32,
    pub h: i32,
    pub fps: i32,
}

fn get_mode(device: &str, index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<Mode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe { EnumDisplaySettingsW(&HSTRING::from(device), index, &mut mode) }
        .as_bool()
        .then_some(Mode {
            w: mode.dmPelsWidth as i32,
            h: mode.dmPelsHeight as i32,
            fps: mode.dmDisplayFrequency as i32,
        })
}

/// 0 when unknown
pub fn get_monitor_dpi(device: &str) -> i32 {
    let (mut x, mut y) = (0, 0);
    Monitor::find(device)
        .filter(|monitor| {
            unsafe { GetDpiForMonitor(monitor.handle, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok()
        })
        .map_or(0, |_| x as i32)
}

/// Attaches a (detached) display at the given mode, or switches an attached one to that mode
fn attach_display(device: &str, mode: Mode, at: POINT) {
    let attached = get_mode(device, ENUM_CURRENT_SETTINGS).is_some_and(|current| current.w > 0);
    let mut want = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_POSITION,
        dmPelsWidth: mode.w as u32,
        dmPelsHeight: mode.h as u32,
        dmDisplayFrequency: mode.fps as u32,
        ..Default::default()
    };
    want.Anonymous1.Anonymous2.dmPosition.x = at.x;
    want.Anonymous1.Anonymous2.dmPosition.y = at.y;
    let flags = CDS_UPDATEREGISTRY | CDS_NORESET;
    let set =
        unsafe { ChangeDisplaySettingsExW(&HSTRING::from(device), Some(&want), None, flags, None) };
    let commit = unsafe { ChangeDisplaySettingsExW(None, None, None, CDS_TYPE(0), None) };
    info!(
        "Desk: {} display {device} to {}x{}@{} at {},{} (set={}, commit={})",
        if attached { "retuned" } else { "attached" },
        mode.w,
        mode.h,
        mode.fps,
        at.x,
        at.y,
        set.0,
        commit.0
    );
}

/// The driver offers a fixed catalog of modes: the smallest one that covers the requested size,
/// at the requested rate or the fastest below it (the desk is then a little larger than the
/// client's screen, which the client simply does not use)
fn pick_mode(device: &str, want: Mode) -> Option<Mode> {
    let modes: Vec<Mode> = (0..)
        .map_while(|index| get_mode(device, ENUM_DISPLAY_SETTINGS_MODE(index)))
        .collect();
    let best = *modes.iter().min_by_key(|mode| {
        let fits = mode.w >= want.w && mode.h >= want.h;
        let area = i64::from(mode.w) * i64::from(mode.h);
        let fast = mode.fps >= want.fps;
        (
            !fits,
            if fits { area } else { -area },
            !fast,
            if fast { mode.fps } else { -mode.fps },
        )
    })?;
    let sizes: String = modes
        .iter()
        .filter(|mode| mode.fps == best.fps)
        .take(24)
        .map(|mode| format!("{}x{} ", mode.w, mode.h))
        .collect();
    info!(
        "Desk: {} modes; picked {}x{}@{} for {}x{}@{} (sizes at {} Hz: {sizes})",
        modes.len(),
        best.w,
        best.h,
        best.fps,
        want.w,
        want.h,
        want.fps,
        best.fps
    );
    Some(best)
}

/// Where the desk goes: under the bottom-most of the host's own displays, aligned to its left
/// edge. Only its top edge then touches another display, and a window the client lets hang off
/// the desk's left, right or bottom (as far as macOS lets a window go) stays on the desk alone:
/// beside a real display it would cross onto it and take its DPI. Nothing goes above the desk's
/// top (macOS keeps windows below its menu bar).
pub fn get_desk_position(monitors: &[RECT]) -> POINT {
    monitors
        .iter()
        .rev()
        .max_by_key(|rect| rect.bottom)
        .map_or_else(POINT::default, |rect| POINT {
            x: rect.left,
            y: rect.bottom,
        })
}

/// Where the atlas goes: right of the right-most of the host's own displays, at its top, away
/// from the desk (under them): no window of the desk crosses onto it
pub fn get_atlas_position(monitors: &[RECT]) -> POINT {
    monitors
        .iter()
        .rev()
        .max_by_key(|rect| rect.right)
        .map_or_else(POINT::default, |rect| POINT {
            x: rect.right,
            y: rect.top,
        })
}

#[derive(Default, Clone)]
pub struct VirtualDisplay {
    /// Made by SudoVDA (any size) rather than the Sunshine driver (its catalog)
    sudovda: bool,
    guid: GUID,
    /// "\\.\DISPLAYn", empty without a display
    pub device: String,
    /// The device path the DPI scale is set through
    pub monitor_path: Vec<u16>,
}

fn remove(sudovda: bool, guid: GUID) -> bool {
    if sudovda {
        sudovda::remove(guid)
    } else {
        virtual_display::remove(guid)
    }
}

impl VirtualDisplay {
    pub fn remove(&mut self) -> bool {
        if self.device.is_empty() {
            return true;
        }
        vdisplay::set_protected(self.guid, &[], false);
        self.device.clear();
        self.monitor_path.clear();
        remove(self.sudovda, self.guid)
    }

    /// Makes sure this display exists at the mode (the driver's nearest when it only has a
    /// catalog; the mode then says what it got) and at the place `get_position` makes of the
    /// host's own monitors, which are all but this one and `other`
    #[allow(clippy::too_many_arguments)]
    pub fn ensure(
        &mut self,
        id: &str,
        name: &str,
        mode: &mut Mode,
        custom: bool,
        sudovda: bool,
        other: &str,
        get_position: fn(&[RECT]) -> POINT,
    ) -> Option<RECT> {
        let get_place = |device: &str| {
            let monitors: Vec<RECT> = Monitor::list()
                .iter()
                .filter(|monitor| monitor.device != device && monitor.device != other)
                .map(|monitor| monitor.rect)
                .collect();
            get_position(&monitors)
        };
        let find_rect = |device: &str| Monitor::find(device).map(|monitor| monitor.rect);
        let has_size =
            |rect: &RECT, mode: Mode| get_width(rect) == mode.w && get_height(rect) == mode.h;
        let is_at = |rect: &RECT, at: POINT| rect.left == at.x && rect.top == at.y;

        if let Some(rect) = find_rect(&self.device) {
            if self.sudovda == sudovda && (!custom || has_size(&rect, *mode)) {
                if !custom && let Some(picked) = pick_mode(&self.device, *mode) {
                    *mode = picked;
                }
                let at = get_place(&self.device);
                let fps = get_mode(&self.device, ENUM_CURRENT_SETTINGS).map_or(0, |mode| mode.fps);
                if has_size(&rect, *mode) && fps == mode.fps && is_at(&rect, at) {
                    return Some(rect);
                }
                attach_display(&self.device, *mode, at);
                for _ in 0..100 {
                    sleep(Duration::from_millis(50));
                    if find_rect(&self.device)
                        .is_some_and(|rect| has_size(&rect, *mode) && is_at(&rect, at))
                    {
                        break;
                    }
                }
                return find_rect(&self.device);
            }
            // A different size (or driver) needs a display created for it
            info!(
                "Desk: recreating {name} for {}x{}{}",
                mode.w,
                mode.h,
                if sudovda { " (SudoVDA)" } else { "" }
            );
            self.remove();
        }
        if !sudovda && !virtual_display::ensure_ready() {
            warn!("Desk: no virtual display driver");
            return None;
        }
        // A fresh monitor identity every time: Windows "remembers window
        // locations based on monitor connection" and would otherwise drag
        // windows that once sat on it back onto it when it reappears, with
        // placements scaled by whatever DPI it had then.
        let stamp = SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_secs());
        let guid: GUID = unsafe { std::mem::transmute(get_stable_guid(&format!("{id}-{stamp}"))) };
        let (width, height, fps) = (mode.w as u32, mode.h as u32, mode.fps as u32);
        let created = if !sudovda && virtual_display::get_driver() == Driver::Sunshine {
            dhhost::set_feeding(true);
            sunshine_vd::Request {
                client_uid: Some(id.into()),
                client_name: Some(name.into()),
                hdr_profile: None,
                width,
                height,
                fps,
                refresh_millihz: fps,
                descriptor_millihz: fps,
                guid,
                hdr_requested: None,
                replace_existing: true,
                preserve_peers: true,
                requested_resolution_only: custom,
            }
            .create()
        } else {
            let request = sudovda::Request {
                client_uid: Some(id.into()),
                client_name: Some(name.into()),
                hdr_profile: None,
                width,
                height,
                fps,
                refresh_millihz: fps,
                guid,
                replace_existing: true,
                preserve_peers: true,
            };
            if sudovda {
                virtual_display::keep_status(|| request.create())
            } else {
                dhhost::set_feeding(true);
                request.create()
            }
        };
        self.sudovda = sudovda;
        self.guid = guid;
        let Some(created) = created else {
            warn!(
                "Desk: the virtual display driver could not create {name} at {}x{}@{}",
                mode.w, mode.h, mode.fps
            );
            return None;
        };
        self.device = created.display_name.unwrap_or_default();
        self.monitor_path = created
            .monitor_path
            .unwrap_or_default()
            .encode_utf16()
            .collect();
        let device: Vec<u16> = self.device.encode_utf16().collect();
        vdisplay::set_protected(guid, &device, true);

        // The driver brings it up detached or at a default mode: attach it at ours
        let mut picked = false;
        let mut present = None;
        for attempt in 0..200 {
            sleep(Duration::from_millis(50));
            if self.device.is_empty() {
                break;
            }
            if !picked
                && !custom
                && let Some(best) = pick_mode(&self.device, *mode)
            {
                *mode = best;
                picked = true;
            }
            if attempt == 10 || attempt == 60 {
                attach_display(&self.device, *mode, get_place(&self.device));
            }
            present = find_rect(&self.device).filter(|rect| {
                has_size(rect, *mode)
                    && get_mode(&self.device, ENUM_CURRENT_SETTINGS)
                        .is_some_and(|current| current.fps + 1 >= mode.fps)
            });
            if present.is_some() {
                break;
            }
        }
        let Some(mut rect) = present else {
            warn!(
                "Desk: {name} did not come up at {}x{}@{}",
                mode.w, mode.h, mode.fps
            );
            vdisplay::set_protected(guid, &[], false);
            remove(sudovda, guid);
            self.device.clear();
            self.monitor_path.clear();
            return None;
        };
        // Some drivers attach a new display at a place of their own: put it where it belongs
        let at = get_place(&self.device);
        if !is_at(&rect, at) {
            attach_display(&self.device, *mode, at);
            for _ in 0..60 {
                sleep(Duration::from_millis(50));
                if let Some(now) = find_rect(&self.device) {
                    rect = now;
                    if is_at(&rect, at) {
                        break;
                    }
                }
            }
        }
        info!(
            "Desk: created {name} {} {}x{}@{} at {},{}",
            self.device, mode.w, mode.h, mode.fps, rect.left, rect.top
        );
        Some(rect)
    }
}

/// Windows puts a taskbar on every display, the desk included; nothing of the desk but its
/// windows must ever be in the picture
pub fn hide_taskbar(monitor: HMONITOR) {
    let class = w!("Shell_SecondaryTrayWnd");
    let mut last = None;
    while let Ok(tray) = unsafe { FindWindowExW(None, last, class, None) } {
        last = Some(tray);
        let window = Window::from(tray);
        if unsafe { MonitorFromWindow(tray, MONITOR_DEFAULTTONULL) } == monitor
            && window.is_visible()
        {
            window.show(SW_HIDE);
            info!("Desk: hid the taskbar on the desk");
        }
    }
}

const BAR_MESSAGE: u32 = WM_APP + 1;

/// The part of the desk the client does not show (the driver's mode is larger than the client's
/// screen) taken out of the desk's work area, the way a taskbar is: hidden app bars on its right
/// and bottom edges. Windows keeps menus, flyouts and tooltips inside the work area and maximizes
/// into it, so nothing lands where the client cannot see it.
pub struct WorkAreaReserve {
    desk: RECT,
    right: i32,
    bottom: i32,
    /// The bars' thread and its ID
    thread: Option<(JoinHandle<()>, u32)>,
}

pub unsafe extern "system" fn default_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl WorkAreaReserve {
    pub fn update(slot: &mut Option<Self>, desk: RECT, (shown_w, shown_h): (i32, i32)) {
        let right = (get_width(&desk) - shown_w).max(0);
        let bottom = (get_height(&desk) - shown_h).max(0);
        if slot
            .as_ref()
            .is_some_and(|slot| (slot.desk, slot.right, slot.bottom) == (desk, right, bottom))
        {
            return;
        }
        *slot = None;
        if right <= 0 && bottom <= 0 {
            return;
        }
        let (started, start) = mpsc::channel();
        let thread = thread::spawn(move || run_bars(desk, right, bottom, started));
        *slot = start.recv().ok().map(|id| Self {
            desk,
            right,
            bottom,
            thread: Some((thread, id)),
        });
    }
}

impl Drop for WorkAreaReserve {
    fn drop(&mut self) {
        if let Some((thread, id)) = self.thread.take() {
            let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            let _ = thread.join();
        }
    }
}

fn create_bar_data(bar: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: bar,
        ..Default::default()
    }
}

/// Our two bars meet in the bottom right corner: the bottom one ends where the right one begins
/// (left overlapping, the shell moves the bottom bar up by the right one's width instead). The
/// shell's suggestion is asked for, as app bars must, but our rectangles are exact: nothing else
/// lives on the desk's edges.
fn place_bar(bar: HWND, edge: u32, desk: &RECT, right: i32, bottom: i32) {
    let mut want = *desk;
    if edge == ABE_RIGHT {
        want.left = desk.right - right;
    } else {
        want.top = desk.bottom - bottom;
        want.right = desk.right - right;
    }
    let mut data = create_bar_data(bar);
    data.uEdge = edge;
    data.rc = want;
    unsafe { SHAppBarMessage(ABM_QUERYPOS, &mut data) };
    let suggested = data.rc;
    data.rc = want;
    unsafe { SHAppBarMessage(ABM_SETPOS, &mut data) };
    let format = |rect: RECT| format!("{},{}-{},{}", rect.left, rect.top, rect.right, rect.bottom);
    debug!(
        "Desk: {} bar wants {}, shell suggests {}, set {}",
        if edge == ABE_RIGHT { "right" } else { "bottom" },
        format(want),
        format(suggested),
        format(data.rc)
    );
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    Window::from(bar).set_position(None, to_bounds(&want), flags);
}

fn run_bars(desk: RECT, right: i32, bottom: i32, started: mpsc::Sender<u32>) {
    let mut message = MSG::default();
    // Creates the thread's queue, for WM_QUIT
    let _ = unsafe { PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE) };
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default().into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(default_window_proc),
        hInstance: instance,
        lpszClassName: w!("SloplightDeskReserve"),
        ..Default::default()
    };
    // Fails harmlessly when already registered
    unsafe { RegisterClassW(&class) };
    let mut bars = Vec::new();
    for (edge, extent) in [(ABE_RIGHT, right), (ABE_BOTTOM, bottom)] {
        if extent <= 0 {
            continue;
        }
        // Never shown: an app bar reserves its edge whether visible or not, and a visible one
        // would be in the picture
        let Ok(bar) = (unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.lpszClassName,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }) else {
            continue;
        };
        let mut data = create_bar_data(bar);
        data.uCallbackMessage = BAR_MESSAGE;
        if unsafe { SHAppBarMessage(ABM_NEW, &mut data) } == 0 {
            let _ = unsafe { DestroyWindow(bar) };
            continue;
        }
        place_bar(bar, edge, &desk, right, bottom);
        bars.push((bar, edge));
    }
    info!(
        "Desk: reserving {right} px right and {bottom} px bottom of the desk's work area ({} bars)",
        bars.len()
    );
    // The shell applies it in a moment: report what it became
    unsafe { SetTimer(None, 0, 1000, None) };
    let _ = started.send(unsafe { GetCurrentThreadId() });
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        if message.message == WM_TIMER && message.hwnd.is_invalid() {
            let _ = unsafe { KillTimer(None, message.wParam.0) };
            let monitor = unsafe { MonitorFromRect(&desk, MONITOR_DEFAULTTONEAREST) };
            if let Some(Monitor { work, .. }) = Monitor::get(monitor) {
                info!(
                    "Desk: work area {},{} {}x{} of {}x{}",
                    work.left,
                    work.top,
                    get_width(&work),
                    get_height(&work),
                    get_width(&desk),
                    get_height(&desk)
                );
            }
            continue;
        }
        if message.message == BAR_MESSAGE && message.wParam.0 == ABN_POSCHANGED as usize {
            for &(bar, edge) in &bars {
                place_bar(bar, edge, &desk, right, bottom);
            }
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    for (bar, _) in bars {
        unsafe {
            SHAppBarMessage(ABM_REMOVE, &mut create_bar_data(bar));
            let _ = DestroyWindow(bar);
        }
    }
}
