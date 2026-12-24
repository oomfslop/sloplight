//! The host's windows as clients list them, act on them and show their icons

use std::ffi::c_void;
use std::thread::sleep;
use std::time::Duration;

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use log::info;
use serde::Serialize;
use windows::Win32::Foundation::{FreeLibrary, HMODULE, HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{
    EnumResourceNamesW, FindResourceW, GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_AS_DATAFILE,
    LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource, LockResource, SizeofResource,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, IsWindowEnabled, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE,
    CWP_SKIPTRANSPARENT, ChildWindowFromPointEx, CreateIconFromResourceEx, DestroyIcon,
    FindWindowExW, GA_ROOTOWNER, GCLP_HICON, GCLP_HICONSM, GUI_INMENUMODE, GUI_POPUPMENUMODE,
    GUITHREADINFO, GW_HWNDNEXT, GetAncestor, GetClassLongPtrW, GetClientRect, GetDesktopWindow,
    GetGUIThreadInfo, GetLastActivePopup, GetShellWindow, GetTopWindow, GetWindow, HICON, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTCLOSE, HTERROR, HTLEFT, HTMAXBUTTON,
    HTMINBUTTON, HTNOWHERE, HTRIGHT, HTSYSMENU, HTTOP, HTTOPLEFT, HTTOPRIGHT, HTTRANSPARENT,
    HWND_BOTTOM, ICON_BIG, ICON_SMALL2, LR_DEFAULTCOLOR, RT_GROUP_ICON, RT_ICON, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, SW_SHOWMINNOACTIVE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SwitchToThisWindow, WM_CLOSE, WM_GETICON,
    WM_NCHITTEST, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, HSTRING, PCWSTR, s, w};

use super::window::{Monitor, Window, get_height, get_process_name, get_width, to_bounds};
use crate::lossless::{enum_windows, get_short_image_path};

/// Rects are x, y, w, h on the virtual screen
#[derive(Serialize)]
pub struct HostWindow {
    hwnd: Window,
    title: String,
    process: String,
    pid: u32,
    /// The frame, without the invisible resize borders
    rect: [i32; 4],
    /// The captured image's extent
    bounds: [i32; 4],
    client: [i32; 4],
    /// Caption bar height (client top - frame top)
    caption: i32,
    /// Frame thickness left, top (excluding the caption), right, bottom
    borders: [i32; 4],
    state: &'static str,
    focused: bool,
    icon: String,
    monitor: String,
    monitor_rect: [i32; 4],
    dpi: u32,
}

/// Streamable: visible, not cloaked, not a tool window, has a title, is a real top-level window
/// (no owner) that is not our own process
fn is_candidate(window: Window) -> bool {
    if !window.is_visible()
        || window.is_cloaked()
        || window.get_owner().is_some()
        || window.get_ex_style().contains(WS_EX_TOOLWINDOW)
    {
        return false;
    }
    let class = window.get_class();
    // The shell's untitled frame windows host system dialogs such as "Open
    // with" (the modern picker); they are streamable, nothing else untitled is.
    (window.has_title() || class == "ApplicationFrameWindow")
        && ![unsafe { GetShellWindow() }, unsafe { GetDesktopWindow() }].contains(&window.into())
        && !window.is_ours()
        // The Windows shell surfaces (Start, search, taskbar hosts)
        && ![
            "Windows.UI.Core.CoreWindow",
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
        ]
        .contains(&class.as_str())
}

fn get_client_rect(window: Window) -> Option<[i32; 4]> {
    let mut client = Default::default();
    unsafe { GetClientRect(window.into(), &mut client) }.ok()?;
    let mut origin = POINT::default();
    let _ = unsafe { ClientToScreen(window.into(), &mut origin) };
    Some([origin.x, origin.y, get_width(&client), get_height(&client)])
}

/// Its caption's height, 0 when unknown
pub fn get_caption_height(window: Window, frame_top: i32) -> i32 {
    get_client_rect(window).map_or(0, |[_, y, ..]| (y - frame_top).max(0))
}

fn describe_host_window(window: Window) -> Option<HostWindow> {
    let pid = window.get_process().0;
    let title = Some(window.get_title()).filter(|title| !title.is_empty());
    let monitor = unsafe { MonitorFromWindow(window.into(), MONITOR_DEFAULTTONEAREST) };
    let monitor = Monitor::get(monitor);
    let mut out = HostWindow {
        hwnd: window,
        title: title.unwrap_or_else(|| "System dialog".into()),
        process: get_process_name(pid),
        pid,
        rect: [0; 4],
        bounds: [0; 4],
        client: [0; 4],
        caption: 0,
        borders: [0; 4],
        state: "minimized",
        focused: window == Window::get_foreground(),
        icon: get_icon_key(window),
        dpi: Some(window.get_dpi()).filter(|dpi| *dpi != 0).unwrap_or(96),
        monitor_rect: monitor
            .as_ref()
            .map_or([0; 4], |monitor| to_bounds(&monitor.rect)),
        monitor: monitor.map(|monitor| monitor.device).unwrap_or_default(),
    };
    if window.is_minimized() {
        // Geometry of a minimized window is meaningless; report the restored placement
        if let Some(placement) = window.get_placement() {
            out.rect = to_bounds(&placement.rcNormalPosition);
        }
        return Some(out);
    }
    if window.is_maximized() {
        out.state = "maximized";
    } else {
        out.state = "normal";
    }
    let frame = window.get_frame()?;
    let client = get_client_rect(window)?;
    let [x, y, w, h] = client;
    out.rect = to_bounds(&frame);
    out.bounds = window
        .get_rect()
        .map_or([0; 4], |bounds| to_bounds(&bounds));
    out.client = client;
    out.borders = [
        (x - frame.left).max(0),
        0,
        (frame.right - (x + w)).max(0),
        (frame.bottom - (y + h)).max(0),
    ];
    // The whole band above the client area is the caption; the top border
    // is folded into it (DWM draws no separate top edge on Windows 10/11).
    out.caption = (y - frame.top).max(0);
    Some(out)
}

pub fn list() -> Vec<HostWindow> {
    let mut windows = Vec::new();
    enum_windows(|window| {
        let window = Window::from(window);
        if is_candidate(window) {
            windows.extend(describe_host_window(window));
        }
        true
    });
    windows
}

/// The window's z-order band: above 1 for system UI, which EnumWindows leaves out
pub fn get_band(window: Window) -> Option<u32> {
    type GetWindowBand = unsafe extern "system" fn(HWND, *mut u32) -> BOOL;
    let user32 = unsafe { GetModuleHandleW(w!("user32.dll")) }.ok()?;
    let get_band = unsafe { GetProcAddress(user32, s!("GetWindowBand")) }?;
    let get_band: GetWindowBand = unsafe { std::mem::transmute(get_band) };
    let mut band = 0;
    unsafe { get_band(window.into(), &mut band) }
        .as_bool()
        .then_some(band)
}

/// Every top-level window, those in other z-order bands (system UI) included
pub fn walk_all_windows() -> impl Iterator<Item = Window> {
    let mut last = None;
    std::iter::from_fn(move || {
        last = unsafe { FindWindowExW(None, last, None, None) }.ok();
        last.map(Window::from)
    })
}

/// Diagnostics: every top-level window, unfiltered
pub fn list_all() -> Vec<String> {
    let describe = |window: Window| {
        let [x, y, w, h] = to_bounds(&window.get_rect().unwrap_or_default());
        let pid = window.get_process().0;
        (
            format!("rect={x},{y} {w}x{h} pid={pid}"),
            format!(
                "cls={} title={} exe={}",
                window.get_class(),
                window.get_title(),
                get_process_name(pid)
            ),
        )
    };
    let get_owner = |window: Window| window.get_owner().unwrap_or(Window::NONE);
    let foreground = Window::get_foreground();
    let mut line = format!("fg={foreground}");
    if foreground != Window::NONE {
        // Windows in other z-order bands (system UI) are not enumerated: the
        // foreground one is shown here regardless
        let (place, names) = describe(foreground);
        line += &format!(
            " band={} vis={} {place} owner={} {names}",
            get_band(foreground).unwrap_or(0),
            i32::from(foreground.is_visible()),
            get_owner(foreground),
        );
    }
    let found = walk_all_windows().any(|window| window == foreground);
    let mut next = unsafe { GetTopWindow(None) }.ok();
    let mut walked = false;
    while let Some(window) = next {
        walked |= Window::from(window) == foreground;
        next = unsafe { GetWindow(window, GW_HWNDNEXT) }.ok();
    }
    line += &format!(" find={} walk={}", i32::from(found), i32::from(walked));
    let mut lines = vec![line];
    enum_windows(|window| {
        let window = Window::from(window);
        let (place, names) = describe(window);
        lines.push(format!(
            "{window} vis={} cloak={} owner={} style=0x{:x} ex=0x{:x} {place} {names}",
            i32::from(window.is_visible()),
            window.get_cloak(),
            get_owner(window),
            window.get_style().0,
            window.get_ex_style().0,
        ));
        true
    });
    lines
}

/// The app's answer to WM_NCHITTEST at a point of the frame: "drag", "min", "max", "close",
/// "border", "client" or "none"
pub fn hit_test(window: Window, x: i32, y: i32) -> &'static str {
    let Some(frame) = window
        .get_frame()
        .filter(|_| window.exists() && !window.is_minimized())
    else {
        return "none";
    };
    let screen = POINT {
        x: frame.left + x,
        y: frame.top + y,
    };
    let point = (u32::from(screen.x as u16) | u32::from(screen.y as u16) << 16) as i32 as isize;
    // Ask like the system routes a click: the deepest visible child under the
    // point first; one that answers HTTRANSPARENT passes it to its parent.
    // (Asking the top-level first is wrong for apps whose top level claims
    // the whole title strip as caption while child windows on top of it, the
    // tabs, take the clicks: Windows Terminal.)
    let mut chain = vec![window];
    let mut last = window;
    for _ in 0..8 {
        let mut client = screen;
        let _ = unsafe { ScreenToClient(last.into(), &mut client) };
        let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        let next = Window::from(unsafe { ChildWindowFromPointEx(last.into(), client, flags) });
        if next == Window::NONE || next == last {
            break;
        }
        chain.push(next);
        last = next;
    }
    let hit = chain
        .iter()
        .rev()
        .filter_map(|window| window.send(WM_NCHITTEST, 0, point, 100))
        .map(|hit| hit as i32)
        .find(|hit| ![HTTRANSPARENT, HTNOWHERE as i32, HTERROR].contains(hit));
    match hit.unwrap_or(HTNOWHERE as i32) as u32 {
        HTCAPTION | HTSYSMENU => "drag",
        HTMINBUTTON => "min",
        HTMAXBUTTON => "max",
        HTCLOSE => "close",
        HTCLIENT => "client",
        HTLEFT | HTRIGHT | HTTOP | HTTOPLEFT | HTTOPRIGHT | HTBOTTOM | HTBOTTOMLEFT
        | HTBOTTOMRIGHT => "border",
        _ => "none",
    }
}

/// The app's own icon, borrowed from it
fn get_icon(window: Window) -> Option<HICON> {
    let get_class_icon = |index| unsafe { GetClassLongPtrW(window.into(), index) };
    [ICON_BIG, ICON_SMALL2]
        .into_iter()
        .filter_map(|size| window.send(WM_GETICON, size as usize, 0, 200))
        .find(|icon| *icon != 0)
        .or_else(|| {
            [GCLP_HICON, GCLP_HICONSM]
                .into_iter()
                .map(get_class_icon)
                .find(|icon| *icon != 0)
        })
        .map(|icon| HICON(icon as *mut c_void))
}

/// A stable cache key of the window's icon, empty without one: equal keys mean equal pictures
pub fn get_icon_key(window: Window) -> String {
    let pid = window.get_process().0;
    if let Some(icon) = get_icon(window) {
        return format!("{:x}-{pid}", icon.0 as usize);
    }
    if get_short_image_path(pid).is_some_and(|path| !path.is_empty()) {
        return format!("exe-{pid}");
    }
    String::new()
}

fn encode_icon(icon: HICON) -> Option<Vec<u8>> {
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let flags = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
    let _apartment = Apartment(unsafe { CoInitializeEx(None, flags) }.is_ok());
    let (mut width, mut height) = (0, 0);
    let pixels = unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let bitmap = factory.CreateBitmapFromHICON(icon).ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &bitmap,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        converter.GetSize(&mut width, &mut height).ok()?;
        let mut pixels = vec![0; width as usize * height as usize * 4];
        converter
            .CopyPixels(std::ptr::null(), width * 4, &mut pixels)
            .ok()?;
        pixels
    };
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels, width, height, ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

/// An icon resource's bytes, which live as long as the module
unsafe fn get_resource<'a>(module: HMODULE, name: PCWSTR, kind: PCWSTR) -> Option<&'a [u8]> {
    unsafe {
        let resource = FindResourceW(Some(module), name, kind);
        if resource.is_invalid() {
            return None;
        }
        let data = LockResource(LoadResource(Some(module), resource).ok()?);
        let size = SizeofResource(Some(module), resource) as usize;
        (!data.is_null()).then(|| std::slice::from_raw_parts(data.cast(), size))
    }
}

/// The largest of an icon group's icons: its size and resource ID
unsafe extern "system" fn find_largest_icon(
    module: HMODULE,
    _: PCWSTR,
    name: PCWSTR,
    largest: isize,
) -> BOOL {
    let largest = unsafe { &mut *(largest as *mut (u32, u16)) };
    let group = unsafe { get_resource(module, name, RT_GROUP_ICON) }.unwrap_or_default();
    // GRPICONDIR: reserved, type and count (16 bits each), then GRPICONDIRENTRYs: width, height
    // (0 for 256), ..., the icon's ID (16 bits)
    let count = group.get(4..6).map_or(0, |count| {
        usize::from(u16::from_le_bytes([count[0], count[1]]))
    });
    if let Some(entries) = group.get(6..6 + count * 14) {
        for entry in entries.as_chunks::<14>().0 {
            let to_size = |size: u8| if size == 0 { 256 } else { u32::from(size) };
            let size = to_size(entry[0]).max(to_size(entry[1]));
            if size > largest.0 {
                *largest = (size, u16::from_le_bytes([entry[12], entry[13]]));
            }
        }
    }
    true.into()
}

fn encode_executable_icon(path: &str) -> Option<Vec<u8>> {
    let flags = LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE;
    let module = unsafe { LoadLibraryExW(&HSTRING::from(path), None, flags) }.ok()?;
    let mut largest = (0u32, 0u16);
    let context = (&raw mut largest) as isize;
    let icon = unsafe {
        let _ = EnumResourceNamesW(
            Some(module),
            RT_GROUP_ICON,
            Some(find_largest_icon),
            context,
        );
        let (size, id) = (
            largest.0 as i32,
            PCWSTR(usize::from(largest.1) as *const u16),
        );
        let icon = (largest.0 != 0 && largest.1 != 0)
            .then(|| get_resource(module, id, RT_ICON))
            .flatten()
            // 0x00030000 is the icon format's version. The icon's own size, or Windows shrinks it
            // to the system's 32 px.
            .and_then(|icon| {
                CreateIconFromResourceEx(icon, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR).ok()
            });
        // The icon keeps its own copy of the bits
        let _ = FreeLibrary(module);
        icon
    }?;
    let png = encode_icon(icon);
    let _ = unsafe { DestroyIcon(icon) };
    png
}

/// The window's large icon as PNG, or its executable's
pub fn get_icon_png(window: Window) -> Option<Vec<u8>> {
    if !window.exists() {
        return None;
    }
    get_icon(window)
        .and_then(encode_icon)
        .or_else(|| encode_executable_icon(&get_short_image_path(window.get_process().0)?))
}

fn tap_key(key: VIRTUAL_KEY) {
    let mut down = INPUT {
        r#type: INPUT_KEYBOARD,
        ..Default::default()
    };
    down.Anonymous.ki.wVk = key;
    let mut up = down;
    up.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
    unsafe { SendInput(&[down, up], size_of::<INPUT>() as i32) };
}

/// The window owning this one at the end of the chain, itself without an owner
pub fn get_root_owner(window: Window) -> Window {
    unsafe { GetAncestor(window.into(), GA_ROOTOWNER) }.into()
}

pub fn get_thread_info(thread: u32) -> Option<GUITHREADINFO> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some(info)
}

pub fn activate(window: Window) -> bool {
    if window.is_minimized() {
        window.show(SW_RESTORE);
    }
    // No AttachThreadInput here: it blocks for as long as the foreground
    // window's thread is busy (a drag in progress) and this runs on a
    // request worker. SwitchToThisWindow is the shell's last resort.
    // A window disabled by its modal dialog cannot take focus; activating
    // it would only shuffle the z-order and leave the dialog behind it.
    // Activate the enabled popup of the chain instead (what Windows does
    // on a click).
    let is_enabled = |window: Window| unsafe { IsWindowEnabled(window.into()) }.as_bool();
    let mut focus = window;
    if !is_enabled(window) {
        let popup = Window::from(unsafe { GetLastActivePopup(window.into()) });
        if popup != Window::NONE && is_enabled(popup) {
            focus = popup;
        }
    }
    let before = Window::get_foreground();
    if before != Window::NONE {
        // The window, or a menu or popup of it, has the focus already: done.
        // (Activating again would close that menu: the fallback below taps a key.)
        if before == focus || get_root_owner(before) == focus || before.get_owner() == Some(focus) {
            info!("Desk trace: activate {focus}: has the focus already (or a popup of it)");
            return true;
        }
        let thread = before.get_process().1;
        if thread == focus.get_process().1
            && get_thread_info(thread)
                .is_some_and(|info| info.flags.0 & (GUI_INMENUMODE | GUI_POPUPMENUMODE).0 != 0)
        {
            info!("Desk trace: activate {focus}: left alone, its thread has a menu open");
            return true;
        }
    }
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let take_foreground = || {
        let set = unsafe { SetForegroundWindow(focus.into()) }.as_bool();
        let _ = unsafe { BringWindowToTop(focus.into()) };
        set && Window::get_foreground() == focus
    };
    let mut how = "directly";
    let mut focused = take_foreground();
    if !focused {
        how = "after a key tap (closes open menus)";
        // The foreground lock: only the process with the last input may
        // set the foreground. A synthetic tap of an unassigned key makes
        // that us. (Not Alt: it puts the focused app in menu mode and
        // can bring up the Alt-Tab peek, which draws the other windows
        // as glass outlines.)
        tap_key(VIRTUAL_KEY(0xE8));
        focused = take_foreground();
    }
    if !focused {
        how = "by SwitchToThisWindow";
        // True plays the Alt-Tab switch (peek)
        unsafe { SwitchToThisWindow(focus.into(), false) };
        focused = Window::get_foreground() == focus;
    }
    info!(
        "Desk trace: activate {focus} (asked {window}, foreground was {before}): {}{how}",
        if focused { "focused " } else { "FAILED " }
    );
    if !focused {
        info!(
            "App windows: could not focus {focus} (foreground is {})",
            Window::get_foreground()
        );
    }
    focused
}

/// A visible menu of this process: a Win32 menu (#32768) or a XAML popup host (Win11 context
/// menus and flyouts)
fn has_open_menu(pid: u32) -> bool {
    let mut found = false;
    enum_windows(|window| {
        let window = Window::from(window);
        if window.is_visible() && window.get_process().0 == pid {
            let class = window.get_class();
            found = class == "#32768"
                || class == "Xaml_WindowedPopupClass"
                || class.contains("PopupWindowSiteBridge")
                || window.get_title() == "PopupHost";
        }
        !found
    });
    found
}

/// Closes the window's open menus (a click on its title bar does that on Windows)
fn dismiss_menus(window: Window) -> bool {
    // Escape closes one menu level, Win32 menus and XAML flyouts alike;
    // sent only while the window's process has the focus and one of its
    // menus is open, so it never reaches the app itself
    let pid = window.get_process().0;
    for _ in 0..5 {
        if Window::get_foreground().get_process().0 != pid || !has_open_menu(pid) {
            return true;
        }
        tap_key(VK_ESCAPE);
        sleep(Duration::from_millis(40));
    }
    !has_open_menu(pid)
}

/// None for an unknown operation; x, y, w and h are of the frame, used by move and resize
pub fn act(window: Window, op: &str, [x, y, w, h]: [i32; 4]) -> Option<bool> {
    let act: fn(Window, [i32; 4]) -> bool = match op {
        "activate" => |window, _| activate(window),
        "move" => |window, [x, y, ..]| {
            // x/y are DWM frame coordinates; SetWindowPos positions the raw window
            // rect, which sits a few pixels outside the visible frame.
            let (dx, dy) = window
                .get_dwm_frame()
                .zip(window.get_rect())
                .map_or((0, 0), |(frame, rect)| {
                    (frame.left - rect.left, frame.top - rect.top)
                });
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            window.set_position(None, [x - dx, y - dy, 0, 0], flags)
        },
        "resize" => |window, [_, _, w, h]| {
            // w/h are the DWM frame size; SetWindowPos wants the GetWindowRect
            // size, which on Windows 10/11 includes invisible resize borders.
            let (dw, dh) =
                window
                    .get_dwm_frame()
                    .zip(window.get_rect())
                    .map_or((0, 0), |(frame, rect)| {
                        (
                            get_width(&rect) - get_width(&frame),
                            get_height(&rect) - get_height(&frame),
                        )
                    });
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            let size = [w.saturating_add(dw).max(1), h.saturating_add(dh).max(1)];
            window.set_position(None, [0, 0, size[0], size[1]], flags)
        },
        "minimize" => |window, _| window.show(SW_MINIMIZE) || window.is_minimized(),
        "restore" => |window, _| window.show(SW_RESTORE) || !window.is_minimized(),
        // Minimized without activating another window (a phone's workspace that isn't in front)
        "stash" => |window, _| window.show(SW_SHOWMINNOACTIVE) || window.is_minimized(),
        "maximize" => |window, _| window.show(SW_MAXIMIZE) || window.is_maximized(),
        "close" => |window, _| window.post(WM_CLOSE, 0),
        // To the bottom of the z-order, without activating
        "lower" => |window, _| {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            window.set_position(Some(HWND_BOTTOM), [0; 4], flags)
        },
        "dismiss" => |window, _| dismiss_menus(window),
        _ => return None,
    };
    Some(window.exists() && act(window, [x, y, w, h]))
}
