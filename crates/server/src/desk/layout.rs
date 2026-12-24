//! What is on a client's desk: its windows, their pictures in the atlas and the host's pointer

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use log::info;
use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_ENUMERATE,
    DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, EnumDesktopWindows, GetUserObjectInformationW,
    HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetSystemMetricsForDpi,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, GA_ROOT, GetAncestor, GetClipCursor, GetCursorInfo, GetSystemMetrics, HWND_TOPMOST,
    IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT, LoadCursorW,
    MINMAXINFO, SM_CXMAXTRACK, SM_CXMINTRACK, SM_CXVIRTUALSCREEN, SM_CYMAXTRACK, SM_CYMINTRACK,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
    SYSTEM_METRICS_INDEX, WM_GETMINMAXINFO, WM_SIZING, WMSZ_BOTTOMRIGHT, WS_CAPTION,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_THICKFRAME,
};
use windows::core::BOOL;

use super::atlas::Source;
use super::display::hide_taskbar;
use super::hold::{self, Stats};
use super::host::{get_band, get_caption_height, get_icon_key, get_thread_info, walk_all_windows};
use super::state::{self, DESKS, Foreground, POINTER_SHIFT, enter_input_desktop};
use super::window::{
    Monitor, ROUNDS_CORNERS, Window, get_height, get_process_name, get_width, intersects, is_empty,
    to_bounds,
};
use super::{paint, platform};
use crate::lossless::enum_windows;

/// A desk's window as clients get it. Rects are x, y, w, h.
#[derive(Default, Serialize)]
pub struct LayoutWindow {
    hwnd: Window,
    /// The owning top-level window (dialogs, popups), 0 for app windows
    owner: Window,
    pid: u32,
    process: String,
    title: String,
    /// "window" (captioned, unowned), "dialog" (captioned, owned), "popup" (caption-less)
    kind: &'static str,
    /// Desk-relative frame (may hang off the desk)
    rect: [i32; 4],
    /// "normal", "minimized", "maximized"
    state: &'static str,
    focused: bool,
    /// Caption height, 0 when unknown or custom
    caption: i32,
    /// The corner radius the OS applies (Windows 11: 8 DIP)
    radius: i32,
    #[serde(flatten)]
    sizing: Sizing,
    /// Stacking order, 0 is bottom-most
    z: usize,
    icon: String,
    /// Where its picture is in the captured atlas, 0 size without one
    slot: [i32; 4],
    /// The same picture on white (x, y), for exact alpha; -1: opaque
    alpha_slot: [i32; 2],
    /// That copy's size relative to the picture
    alpha_scale: f64,
    /// Or as edges: width, then the atlas origin of top, bottom, left, right
    alpha_strips: Vec<i32>,
    /// Its picture shows it fully painted at its current size (after a resize the app needs a
    /// moment; until then the client keeps showing the last picture that was)
    stable: bool,
    /// The picture's scale in the atlas (below 1 only when it is full)
    scale: f64,
    /// With a scale below 1: the parts the user sees 1:1 (x, y, w, h in the frame; x, y in the
    /// atlas)
    pieces: Vec<[i32; 6]>,
}

impl LayoutWindow {
    fn create(window: Window) -> Self {
        let pid = window.get_process().0;
        Self {
            hwnd: window,
            pid,
            process: get_process_name(pid),
            title: window.get_title(),
            icon: get_icon_key(window),
            alpha_slot: [-1, -1],
            alpha_scale: 1.0,
            stable: true,
            scale: 1.0,
            ..Self::default()
        }
    }

    fn is_popup(&self) -> bool {
        self.kind == "popup"
    }

    /// Hides what is under it
    fn covers(&self) -> bool {
        self.state != "minimized" && !self.is_popup()
    }

    fn hash_visible(&self, hash: &mut DefaultHasher) {
        (self.hwnd, self.owner, self.rect, self.slot, self.alpha_slot).hash(hash);
        (&self.alpha_strips, &self.pieces, self.focused, self.stable).hash(hash);
        (self.caption, self.radius, self.z, self.state).hash(hash);
        (&self.title, self.kind, &self.sizing).hash(hash);
    }
}

#[derive(Default, Serialize)]
pub struct Layout {
    /// Bottom-most first
    pub windows: Vec<LayoutWindow>,
    /// Changes with what the client reacts to
    #[serde(serialize_with = "serialize_text")]
    pub etag: u64,
    /// When the snapshot became true, on the frames' clock
    pub ts: u32,
    /// The host pointer's shape: arrow, ibeam, hand, we, ns, nwse, nesw, all, cross, no, wait,
    /// progress, help, uparrow
    cursor: &'static str,
    /// What syncing the atlas took (diagnostics)
    atlas_us: u64,
    /// The layout number frames showing this layout carry
    seq: u16,
    /// The window that has confined the pointer to itself (games)
    #[serde(serialize_with = "serialize_window")]
    pointer_lock: Option<Window>,
    /// Diagnostics
    hard_repacks: u32,
    ghosts: u32,
    hold: Stats,
    /// A picture changed place in the atlas
    #[serde(skip)]
    pub moved: bool,
}

fn serialize_text<S: serde::Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn serialize_window<S: serde::Serializer>(
    window: &Option<Window>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match window {
        Some(window) => window.serialize(serializer),
        None => serializer.serialize_str(""),
    }
}

/// Whether the client's desk is open with no windows on it (as of the last layout): a session
/// standing by for the first window. Its stream sends nothing while nothing changes.
pub fn is_standing_by(client: &str) -> bool {
    DESKS
        .lock()
        .get(client)
        .is_some_and(|desk| desk.open && !desk.occupied)
}

/// Whether Alt-Tab would list it (no tool window, activatable) at window size: dialogs and apps
/// drawing their own frame ("Open with", frameless apps). Menus, tooltips and drop-downs are tool
/// windows, owned, or no-activate.
fn is_frameless_window(window: Window, rect: &RECT) -> bool {
    window.get_owner().is_none()
        && (window.get_ex_style() & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)).0 == 0
        && get_width(rect) >= 200
        && get_height(rect) >= 150
}

/// A window an app on the desk opens (Ctrl-N, "open in new window") lands where Windows puts it,
/// usually on the host's own display: it comes to the desk, cascaded from that app's front
/// window, so it shows on the client like the others. Only new windows of processes already on
/// the desk; looked for at most ten times a second.
///
/// Likewise a window already open elsewhere that takes the foreground from a desk window (a file
/// opened from the desk goes to an app's existing window): the user is working with it now.
fn adopt_new_windows(client: &str) {
    let (
        Monitor {
            rect: desk, work, ..
        },
        adopted,
        seen,
        before,
    ) = {
        let mut desks = DESKS.lock();
        let Some(desk) = desks.get_mut(client).filter(|desk| desk.open) else {
            return;
        };
        let now = Instant::now();
        if desk
            .seen_at
            .is_some_and(|at| now - at < Duration::from_millis(100))
        {
            return;
        }
        desk.seen_at = Some(now);
        let Some(monitor) = desk.find_monitor() else {
            return;
        };
        let adopted: Vec<Window> = desk.adopted.keys().copied().collect();
        (monitor, adopted, desk.seen.clone(), desk.foreground.clone())
    };
    let pids: BTreeSet<u32> = adopted
        .into_iter()
        .filter(|window| window.exists())
        .map(|window| window.get_process().0)
        .filter(|pid| *pid != 0)
        .collect();
    let mut windows = Vec::new();
    enum_windows(|window| {
        let window = Window::from(window);
        if window.is_visible()
            && !window.is_minimized()
            && !window.is_cloaked()
            // Owned by a window of the user's: its dialog, it goes with that one.
            // An owner nobody sees (the shell's Properties sheets have one) makes
            // it a window of its own
            && !window.get_owner().is_some_and(Window::is_visible)
            && (window.get_ex_style() & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)).0 == 0
            && window.has_title()
            && !window.is_ours()
        {
            windows.push((window, window.get_process().0));
        }
        true
    });
    // The frame of each process's front-most window on the desk (they come top to bottom)
    let mut front_of = BTreeMap::<u32, RECT>::new();
    for (window, pid) in &windows {
        if !front_of.contains_key(pid)
            && let Some(frame) = window.get_frame()
            && intersects(&frame, &desk)
        {
            front_of.insert(*pid, frame);
        }
    }
    // The place on the desk where a window of this frame is cascaded from another
    let cascade = |from: &RECT, frame: &RECT| {
        let fit = |at: i32, start: i32, end: i32| at.clamp(start, end.max(start));
        let x = fit(from.left + 48, work.left, work.right - get_width(frame));
        let y = fit(from.top + 48, work.top, work.bottom - get_height(frame));
        (x - desk.left, y - desk.top)
    };
    let mut to_adopt = Vec::<(Window, (i32, i32))>::new();
    for (window, pid) in &windows {
        if seen.as_ref().is_none_or(|seen| seen.contains(window)) {
            continue;
        }
        let process = get_process_name(*pid);
        // An elevation prompt (UAC not on the secure desktop) is the client's
        // business wherever it opens: it comes over, in the middle
        let prompt = process.eq_ignore_ascii_case("consent.exe");
        let ours = prompt || pids.contains(pid);
        let frame = window.get_frame();
        let on_desk = frame.is_some_and(|frame| intersects(&frame, &desk));
        // Every window that appears while windows are streamed, and what
        // becomes of it here (one that never shows on the client is in this list)
        info!(
            "Desk: new window {window} [{}] of {process}{}",
            window.get_title(),
            if on_desk {
                " on the desk"
            } else if frame.is_none() {
                " (no frame)"
            } else if ours {
                " elsewhere, its app is on the desk"
            } else {
                " elsewhere: no app of it on the desk, left there"
            }
        );
        let Some(frame) = frame.filter(|_| ours && !on_desk) else {
            continue;
        };
        if prompt {
            let x = ((get_width(&work) - get_width(&frame)) / 2).max(0) + work.left - desk.left;
            let y = ((get_height(&work) - get_height(&frame)) / 2).max(0) + work.top - desk.top;
            to_adopt.push((*window, (x, y)));
        } else if let Some(front) = front_of.get(pid) {
            to_adopt.push((*window, cascade(front, &frame)));
        }
    }
    // The foreground went from a desk window to one elsewhere. Only while
    // that desk window is still there: when it closes or is minimized,
    // Windows hands the foreground to the next window in line by itself
    // (the user did not go to it)
    let foreground = Window::get_foreground();
    let frame = foreground.get_frame();
    let frame_on_desk = frame.filter(|frame| intersects(frame, &desk));
    // (a menu the user picked something from closes as the foreground
    // moves: that move is the user's doing)
    let before_still_there = before.popup
        || (before.window.exists() && before.window.is_visible() && !before.window.is_minimized());
    if foreground != before.window
        && before_still_there
        && frame_on_desk.is_none()
        && let (Some(before), Some(frame)) = (&before.frame, &frame)
        && windows.iter().any(|(window, _)| *window == foreground)
        && !to_adopt.iter().any(|(window, _)| *window == foreground)
    {
        to_adopt.push((foreground, cascade(before, frame)));
    }
    if foreground != before.window {
        info!(
            "Desk trace: foreground {}{} <- {}",
            foreground.describe(),
            if frame_on_desk.is_some() {
                " (on the desk)"
            } else {
                " (elsewhere)"
            },
            before.window.describe()
        );
    }
    let now_seen: BTreeSet<Window> = windows.into_iter().map(|(window, _)| window).collect();
    for gone in seen.iter().flat_map(|seen| seen.difference(&now_seen)) {
        info!("Desk trace: window {} left the list", gone.describe());
    }
    // As the layout tells windows from popups
    let popup = foreground != Window::NONE
        && !foreground.get_style().contains(WS_CAPTION)
        && !is_frameless_window(foreground, &foreground.get_rect().unwrap_or_default());
    {
        let mut desks = DESKS.lock();
        let Some(desk) = desks.get_mut(client) else {
            return;
        };
        desk.seen = Some(now_seen);
        desk.foreground = Foreground {
            window: foreground,
            frame: frame_on_desk,
            popup,
        };
    }
    for (window, (x, y)) in to_adopt {
        info!(
            "Desk: window {window} is new to an app on the desk or took the foreground from it; bringing it over"
        );
        state::adopt(client, window, [x, y, 0, 0]);
    }
}

/// The host pointer's shape, by the system cursor it is (apps' own cursors are drawn as arrows):
/// the client shows the Mac's equivalent. And its confinement to a part of the screen (games hold
/// the pointer with ClipCursor).
fn read_cursor() -> (&'static str, Option<RECT>) {
    // The pointer belongs to the interactive desktop: this request thread
    // has to be on it to see the real cursor, and back on its own after
    // (with a UAC prompt up the interactive desktop is the secure one, and
    // the windows are on ours)
    let _desktop = enter_input_desktop();
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    let read = unsafe { GetCursorInfo(&mut info) }.is_ok();
    let mut clip = RECT::default();
    let clipped = unsafe { GetClipCursor(&mut clip) }.is_ok();
    let screen = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|index| unsafe { GetSystemMetrics(index) });
    let clip = Some(clip).filter(|clip| clipped && to_bounds(clip) != screen && !is_empty(clip));
    let shape = [
        (IDC_ARROW, "arrow"),
        (IDC_IBEAM, "ibeam"),
        (IDC_HAND, "hand"),
        (IDC_SIZEWE, "we"),
        (IDC_SIZENS, "ns"),
        (IDC_SIZENWSE, "nwse"),
        (IDC_SIZENESW, "nesw"),
        (IDC_SIZEALL, "all"),
        (IDC_CROSS, "cross"),
        (IDC_NO, "no"),
        (IDC_WAIT, "wait"),
        (IDC_APPSTARTING, "progress"),
        (IDC_HELP, "help"),
        (IDC_UPARROW, "uparrow"),
    ]
    .into_iter()
    .filter(|_| read && !info.hCursor.is_invalid())
    .find(|(id, _)| unsafe { LoadCursorW(None, *id) } == Ok(info.hCursor))
    .map_or("arrow", |(_, name)| name);
    (shape, clip)
}

#[derive(Clone, Copy)]
struct SecurePrompt {
    window: Window,
    /// Where it is (screen)
    rect: RECT,
}

/// The largest visible window of the desktop that is not a backdrop covering its display
fn find_prompt(desktop: HDESK) -> Option<Window> {
    unsafe extern "system" fn visit(
        window: windows::Win32::Foundation::HWND,
        context: LPARAM,
    ) -> BOOL {
        let best = unsafe { &mut *(context.0 as *mut (i64, Option<Window>)) };
        let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
        let window = Window::from(window);
        if window.is_visible()
            && let Some(rect) = window.get_rect()
            && let Some(monitor) = Monitor::get(monitor)
        {
            let (w, h) = (get_width(&rect), get_height(&rect));
            let covers = |size: i32, full: i32| i64::from(size) >= i64::from(full) * 9 / 10;
            let backdrop =
                covers(w, get_width(&monitor.rect)) && covers(h, get_height(&monitor.rect));
            let area = i64::from(w) * i64::from(h);
            if w > 0 && h > 0 && !backdrop && area > best.0 {
                *best = (area, Some(window));
            }
        }
        true.into()
    }
    let mut best = (0i64, None::<Window>);
    let context = LPARAM((&raw mut best) as isize);
    let _ = unsafe { EnumDesktopWindows(Some(desktop), Some(visit), context) };
    best.1
}

/// The prompt on the secure desktop while that is where input goes (UAC): moved to `to` (screen),
/// where the session's capture sees it
fn move_secure_prompt(to: POINT) -> Option<SecurePrompt> {
    let access = DESKTOP_ACCESS_FLAGS(
        DESKTOP_READOBJECTS.0
            | DESKTOP_ENUMERATE.0
            | DESKTOP_WRITEOBJECTS.0
            | GENERIC_READ.0
            | GENERIC_WRITE.0,
    );
    let input = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
    let mut name = [0u16; 64];
    let _ = unsafe {
        GetUserObjectInformationW(
            HANDLE(input.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    let name = String::from_utf16_lossy(&name);
    let mut found = None;
    if !name.trim_end_matches('\0').eq_ignore_ascii_case("Default") {
        let desktop = input.0 as usize;
        // A thread of its own: only a thread without windows can join the
        // secure desktop
        found = thread::spawn(move || {
            let desktop = HDESK(desktop as *mut _);
            unsafe {
                SetThreadDesktop(desktop).ok()?;
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let window = find_prompt(desktop)?;
            let get_frame = || window.get_dwm_frame().or_else(|| window.get_rect());
            let mut rect = get_frame()?;
            if (rect.left, rect.top) != (to.x, to.y) {
                let outer = window.get_rect()?;
                let x = to.x - (rect.left - outer.left);
                let y = to.y - (rect.top - outer.top);
                let flags = SWP_NOSIZE | SWP_NOACTIVATE;
                window.set_position(Some(HWND_TOPMOST), [x, y, 0, 0], flags);
                rect = get_frame()?;
            }
            Some(SecurePrompt { window, rect })
        })
        .join()
        .ok()
        .flatten();
    }
    let _ = unsafe { CloseDesktop(input) };
    found
}

/// How an app lets its window be sized: the smallest and largest frame, and the steps it snaps
/// sizes to while the user drags an edge (terminals snap to character cells), so the client's
/// window resizes the same way
#[derive(Clone, Hash, Serialize)]
struct Sizing {
    /// 0 when unknown
    min: [i32; 2],
    /// 0 without a limit
    max: [i32; 2],
    /// Has a sizing border at all
    resizable: bool,
    step: [i32; 2],
    /// A frame size on the step grid (the current one need not be)
    step_base: [i32; 2],
}

impl Default for Sizing {
    fn default() -> Self {
        Self {
            min: [0, 0],
            max: [0, 0],
            resizable: true,
            step: [1, 1],
            step_base: [0, 0],
        }
    }
}

fn find_common_divisor(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Asked of the app itself (both messages are marshalled to other processes): WM_GETMINMAXINFO,
/// and WM_SIZING with a few sizes past the current one, the step being what all the snapped sizes
/// have in common. Kept for a few seconds per window and size (a font change alters the step but
/// not the size).
fn get_sizing(window: Window, frame: &RECT) -> Sizing {
    struct Cached {
        size: [i32; 2],
        dpi: u32,
        at: Instant,
        sizing: Sizing,
    }
    static CACHE: Mutex<BTreeMap<Window, Cached>> = Mutex::new(BTreeMap::new());

    let mut cache = CACHE.lock();
    let Some(rect) = window.get_rect() else {
        return Sizing::default();
    };
    let size = [get_width(&rect), get_height(&rect)];
    let dpi = window.get_dpi();
    let now = Instant::now();
    if let Some(cached) = cache.get(&window)
        && (cached.size, cached.dpi) == (size, dpi)
        && now - cached.at < Duration::from_secs(5)
    {
        return cached.sizing.clone();
    }
    cache.retain(|window, _| window.exists());
    let mut sizing = Sizing {
        resizable: window.get_style().contains(WS_THICKFRAME),
        ..Default::default()
    };
    // The frame is the window without its invisible resize borders
    let border = [size[0] - get_width(frame), size[1] - get_height(frame)];
    let get_metrics = |x: SYSTEM_METRICS_INDEX, y: SYSTEM_METRICS_INDEX| {
        [x, y].map(|index| unsafe { GetSystemMetricsForDpi(index, dpi) })
    };
    let to_point = |[x, y]: [i32; 2]| POINT { x, y };
    // The default is the size of the whole virtual screen: no limit
    let unlimited = get_metrics(SM_CXMAXTRACK, SM_CYMAXTRACK);
    let mut limits = MINMAXINFO {
        ptMinTrackSize: to_point(get_metrics(SM_CXMINTRACK, SM_CYMINTRACK)),
        ptMaxTrackSize: to_point(unlimited),
        ..Default::default()
    };
    let context = (&raw mut limits) as isize;
    if window.send(WM_GETMINMAXINFO, 0, context, 50).is_some() {
        let min = [limits.ptMinTrackSize.x, limits.ptMinTrackSize.y];
        let max = [limits.ptMaxTrackSize.x, limits.ptMaxTrackSize.y];
        for axis in 0..2 {
            sizing.min[axis] = min[axis].saturating_sub(border[axis]).max(0);
            if max[axis] > 0 && max[axis] < unlimited[axis] {
                sizing.max[axis] = (max[axis] - border[axis]).max(sizing.min[axis]);
            }
        }
    }
    if sizing.resizable {
        // The snapped sizes are on the app's grid, which the current size
        // need not be (a terminal sized by other means): the step is what
        // their differences have in common, the grid goes through the first
        let snap = |by: i32| {
            let mut snapped = RECT {
                right: rect.right + by,
                bottom: rect.bottom + by,
                ..rect
            };
            let context = (&raw mut snapped) as isize;
            window.send(WM_SIZING, WMSZ_BOTTOMRIGHT as usize, context, 50)?;
            Some([get_width(&snapped), get_height(&snapped)])
        };
        let snapped: Option<Vec<[i32; 2]>> = [37, 50, 63, 100, 200].into_iter().map(snap).collect();
        if let Some([first, others @ ..]) = snapped.as_deref() {
            for axis in 0..2 {
                let step = others.iter().fold(0, |step, size| {
                    find_common_divisor(step, size[axis].abs_diff(first[axis]))
                });
                if (2..=64).contains(&step) {
                    sizing.step[axis] = step as i32;
                    sizing.step_base[axis] = first[axis] - border[axis];
                }
            }
        }
    }
    let cached = Cached {
        size,
        dpi,
        at: now,
        sizing: sizing.clone(),
    };
    cache.insert(window, cached);
    sizing
}

/// A window on the desk, before it is told what it is
struct Raw {
    window: Window,
    rect: RECT,
    thread: u32,
    owner: Option<Window>,
    captioned: bool,
}

/// The windows on the desk, bottom-most first
fn list_raw_windows(desk: &RECT) -> Vec<Raw> {
    let visit = |window: Window| -> Option<Raw> {
        if !window.is_visible() || window.is_minimized() || window.is_cloaked() {
            return None;
        }
        let rect = window.get_frame().filter(|rect| intersects(rect, desk))?;
        match &window.get_class()[..] {
            "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "IME" => return None,
            // The shell's XAML hosts are its full-screen overlays (Alt-Tab, task
            // view) but also real dialogs ("Open with"): only the overlays are left out
            "XamlExplorerHostIslandWindow"
                if get_width(&rect) * 10 >= get_width(desk) * 9
                    && get_height(&rect) * 10 >= get_height(desk) * 9 =>
            {
                return None;
            }
            _ => {}
        }
        let style = window.get_style();
        Some(Raw {
            window,
            rect,
            thread: window.get_process().1,
            owner: window.get_owner(),
            captioned: style.contains(WS_CAPTION) || is_frameless_window(window, &rect),
        })
    };
    let mut windows = Vec::new();
    enum_windows(|window| {
        windows.extend(visit(window.into()));
        true
    });
    // System UI in z-order bands of its own (the "Open with" dialog, ...) is
    // not enumerated by EnumWindows; FindWindowEx walks those too. They stack
    // above the desktop's windows.
    let known: BTreeSet<Window> = windows.iter().map(|raw| raw.window).collect();
    let mut top_first: Vec<Raw> = walk_all_windows()
        .filter(|window| !known.contains(window))
        .filter_map(visit)
        // Only windows outside the desktop band: the rest EnumWindows saw (or
        // left out on purpose)
        .filter(|raw| get_band(raw.window).is_some_and(|band| band > 1))
        .collect();
    top_first.append(&mut windows);
    top_first.reverse();
    top_first
}

/// The top-level window an unowned popup (Win32 menu, combo list) belongs to, one of its thread
/// on the desk. Threads with several (browsers): the thread's active window (menus open from it),
/// else the top-most one the popup starts in, else the top-most one.
fn find_popup_owner(popup: &Raw, windows: &[Raw]) -> Option<Window> {
    let active = get_thread_info(popup.thread)
        .map(|info| Window::from(unsafe { GetAncestor(info.hwndActive, GA_ROOT) }));
    let of_thread = || {
        windows.iter().rev().filter(|other| {
            other.window != popup.window
                && other.thread == popup.thread
                && other.owner.is_none()
                && other.captioned
        })
    };
    let (x, y) = (popup.rect.left, popup.rect.top);
    let is_inside =
        |rect: &RECT| x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom;
    of_thread()
        .find(|other| Some(other.window) == active)
        .or_else(|| of_thread().find(|other| is_inside(&other.rect)))
        .or_else(|| of_thread().next())
        .map(|other| other.window)
}

fn list_windows(desk: &RECT, adopted: &[Window]) -> Vec<LayoutWindow> {
    let foreground = Window::get_foreground();
    let mut windows = Vec::new();
    // Adopted windows that are minimized are off the desk but still the
    // client's: list them so their client windows live on (minimized too)
    for &window in adopted.iter().rev() {
        if !window.exists() || !window.is_minimized() {
            continue;
        }
        let Some(placement) = window.get_placement() else {
            continue;
        };
        let [x, y, w, h] = to_bounds(&placement.rcNormalPosition);
        windows.push(LayoutWindow {
            kind: "window",
            rect: [x - desk.left, y - desk.top, w, h],
            state: "minimized",
            radius: if *ROUNDS_CORNERS { 8 } else { 0 },
            ..LayoutWindow::create(window)
        });
    }
    let raws = list_raw_windows(desk);
    for raw in &raws {
        let window = raw.window;
        if window.is_ours() {
            continue;
        }
        let maximized = window.is_maximized();
        // (A popup inside its owner is listed too: a window's thumbnail never
        // holds its popups, each is a window of its own.)
        let mut out = LayoutWindow {
            kind: match (raw.captioned, raw.owner) {
                (false, _) => "popup",
                (true, Some(_)) => "dialog",
                (true, None) => "window",
            },
            owner: raw
                .owner
                .or_else(|| {
                    (!raw.captioned)
                        .then(|| find_popup_owner(raw, &raws))
                        .flatten()
                })
                .unwrap_or_default(),
            // Unclipped: a window the client pushed partly off its
            // screen hangs off the desk by the same amount
            rect: [
                raw.rect.left - desk.left,
                raw.rect.top - desk.top,
                get_width(&raw.rect),
                get_height(&raw.rect),
            ],
            state: if maximized { "maximized" } else { "normal" },
            focused: window == foreground,
            ..LayoutWindow::create(window)
        };
        if window.get_style().contains(WS_CAPTION) {
            out.caption = get_caption_height(window, raw.rect.top);
        }
        if *ROUNDS_CORNERS && !maximized {
            let dpi = match window.get_dpi() {
                0 => 96,
                dpi => dpi,
            };
            out.radius = (8 * dpi / 96) as i32;
        }
        if raw.captioned && !maximized && !window.is_hung() {
            out.sizing = get_sizing(window, &raw.rect);
        }
        windows.push(out);
    }
    windows
}

/// Popups seen lately
struct SeenPopup {
    /// Appeared or changed size
    since: Instant,
    appeared: Instant,
    size: [i32; 2],
    /// The rect the client last got
    shown: Option<[i32; 4]>,
}

#[derive(Default)]
struct PopupState {
    /// Keep their last picture on the client
    unready: BTreeSet<Window>,
    /// Not done with an opening animation
    opening: BTreeSet<Window>,
}

/// A popup that has just appeared, or changed size (menus reuse their window), may not have drawn
/// itself at that size yet: DWM then shows a placeholder (a gradient with the app's icon) in its
/// thumbnail. A new one comes over once it has had a few frames to draw; a resized one keeps its
/// last place and picture meanwhile.
fn hold_new_popups(windows: &mut Vec<LayoutWindow>) -> PopupState {
    static SEEN: Mutex<BTreeMap<Window, SeenPopup>> = Mutex::new(BTreeMap::new());

    let now = Instant::now();
    let mut state = PopupState::default();
    let mut seen = SEEN.lock();
    seen.retain(|popup, _| windows.iter().any(|window| window.hwnd == *popup));
    windows.retain_mut(|window| {
        if !window.is_popup() {
            return true;
        }
        let size = [window.rect[2], window.rect[3]];
        let popup = seen.entry(window.hwnd).or_insert(SeenPopup {
            since: now,
            appeared: now,
            size,
            shown: None,
        });
        if popup.size != size {
            popup.since = now;
            popup.size = size;
        }
        if now - popup.appeared < Duration::from_millis(300) {
            state.opening.insert(window.hwnd);
        }
        if now - popup.since >= Duration::from_millis(50) {
            popup.shown = Some(window.rect);
            return true;
        }
        let Some(shown) = popup.shown else {
            return false;
        };
        state.unready.insert(window.hwnd);
        window.rect = shown;
        true
    });
    state
}

/// How much of a window shows (stacking and positions mirror the client's, so this is what the
/// client shows). When the atlas is full, windows hidden behind others go smaller first.
fn get_visible_area(windows: &[LayoutWindow], index: usize) -> i64 {
    const GRID: i32 = 24;
    let [x, y, w, h] = windows[index].rect;
    let mut shown = 0;
    for row in 0..GRID {
        for column in 0..GRID {
            let px = x + (2 * column + 1) * w / (2 * GRID);
            let py = y + (2 * row + 1) * h / (2 * GRID);
            let covered = windows[index + 1..].iter().any(|other| {
                let [ox, oy, ow, oh] = other.rect;
                other.covers() && px >= ox && py >= oy && px < ox + ow && py < oy + oh
            });
            shown += i64::from(!covered);
        }
    }
    i64::from(w) * i64::from(h) * shown / i64::from(GRID * GRID)
}

/// The parts of a window the user sees, in its frame: 32 px cells, each shown unless one window
/// above covers it whole or it is off the desk, grown by a cell (a window moved or uncovered on
/// the client has real pixels there before the host catches up), as 256 px tiles. The atlas keeps
/// these 1:1 when the window goes smaller.
fn get_visible_parts(windows: &[LayoutWindow], index: usize, desk: &RECT) -> Vec<RECT> {
    const CELL: i32 = 32;
    // As fixed tiles of the frame: what a move uncovers or covers changes
    // only the tiles at the edge, the others keep their place in the atlas
    const TILE: i32 = 256 / CELL;
    let [x, y, w, h] = windows[index].rect;
    let mut tiles = BTreeSet::new();
    for row in 0..(h + CELL - 1) / CELL {
        for column in 0..(w + CELL - 1) / CELL {
            let (left, top) = (x + column * CELL, y + row * CELL);
            let (right, bottom) = ((left + CELL).min(x + w), (top + CELL).min(y + h));
            if right <= 0 || bottom <= 0 || left >= get_width(desk) || top >= get_height(desk) {
                continue;
            }
            let covered = windows[index + 1..].iter().any(|other| {
                let [ox, oy, ow, oh] = other.rect;
                other.covers() && left >= ox && top >= oy && right <= ox + ow && bottom <= oy + oh
            });
            if covered {
                continue;
            }
            for row in [row - 1, row + 1] {
                for column in [column - 1, column + 1] {
                    tiles.insert((row.div_euclid(TILE), column.div_euclid(TILE)));
                }
            }
        }
    }
    const SIZE: i32 = TILE * CELL;
    tiles
        .into_iter()
        .map(|(row, column)| RECT {
            left: column * SIZE,
            top: row * SIZE,
            right: ((column + 1) * SIZE).min(w),
            bottom: ((row + 1) * SIZE).min(h),
        })
        .filter(|part| part.left >= 0 && part.top >= 0 && !is_empty(part))
        .collect()
}

/// What the atlas is to draw: a slot for each window (with a copy on white for popups, whose
/// transparency matters: menus with their shadows, tooltips)
fn list_sources(
    windows: &[LayoutWindow],
    popups: &PopupState,
    options: &state::Options,
    desk: &RECT,
) -> Vec<Source> {
    let focus = windows.iter().find(|window| window.focused);
    let mut sources = Vec::new();
    for (index, window) in windows.iter().enumerate() {
        if window.state == "minimized" || popups.unready.contains(&window.hwnd) {
            continue;
        }
        let popup = window.is_popup();
        // The window the user works in (and its menus) stays sharp whatever
        // covers it
        let owned_by_focus = focus.is_some_and(|focus| focus.hwnd == window.owner);
        let focused = window.focused || (popup && owned_by_focus);
        // Popups (menus, tooltips) are what the user is reading: never the ones
        // drawn smaller
        let most = i64::from(i32::MAX / 4);
        let priority = get_visible_area(windows, index).min(most) as i32
            + if popup {
                i32::MAX / 2
            } else if focused {
                i32::MAX / 4
            } else {
                0
            };
        let visible = if popup {
            Vec::new()
        } else {
            get_visible_parts(windows, index, desk)
        };
        // Covered whole by others: not in the stream at all (the client keeps
        // its last picture until it shows again)
        if options.skip_covered && !focused && !popup && visible.is_empty() {
            continue;
        }
        // In the background: a lower frame rate (the focused window, its
        // dialogs and popups at full)
        let owns_focus = focus.is_some_and(|focus| focus.owner == window.hwnd);
        let background = !(focused || owned_by_focus || owns_focus || popup);
        sources.push(Source {
            window: window.hwnd,
            size: (window.rect[2], window.rect[3]),
            alpha: popup,
            priority,
            visible,
            settled: !popups.opening.contains(&window.hwnd),
            divisor: if background {
                options.unfocused_divisor
            } else {
                1
            },
            background,
        });
    }
    sources
}

/// A UAC prompt: the secure desktop is what the displays show now, our atlas included. The prompt
/// is brought onto the atlas display and shown as a dialog in the middle of the client's screen;
/// the pointer goes to it there; the other windows keep their last picture meanwhile.
fn show_secure_prompt(windows: &mut Vec<LayoutWindow>, desk: &RECT, atlas: Option<&Monitor>) {
    static CHECKED: Mutex<Option<(Instant, Option<SecurePrompt>)>> = Mutex::new(None);

    let found = {
        let mut checked = CHECKED.lock();
        match (atlas, &*checked) {
            (None, _) => None,
            (Some(_), Some((at, prompt))) if at.elapsed() <= Duration::from_millis(100) => *prompt,
            (Some(atlas), _) => {
                let prompt = move_secure_prompt(POINT {
                    x: atlas.rect.left + 16,
                    y: atlas.rect.top + 16,
                });
                *checked = Some((Instant::now(), prompt));
                prompt
            }
        }
    };
    let mut shift = [0, 0];
    if let (Some(SecurePrompt { window, rect }), Some(atlas)) = (found, atlas) {
        let (w, h) = (get_width(&rect), get_height(&rect));
        let x = ((get_width(desk) - w) / 2).max(0);
        let y = ((get_height(desk) - h) / 2).max(0);
        for window in &mut *windows {
            window.slot[2..].fill(0);
            window.alpha_slot = [-1, -1];
            window.pieces.clear();
            window.focused = false;
        }
        windows.push(LayoutWindow {
            hwnd: window,
            kind: "dialog",
            title: "User Account Control".into(),
            process: "consent.exe".into(),
            rect: [x, y, w, h],
            state: "normal",
            focused: true,
            radius: 8,
            slot: [rect.left - atlas.rect.left, rect.top - atlas.rect.top, w, h],
            alpha_slot: [-1, -1],
            alpha_scale: 1.0,
            stable: true,
            scale: 1.0,
            z: windows.len(),
            ..Default::default()
        });
        shift = [rect.left - (desk.left + x), rect.top - (desk.top + y)];
    }
    for (shared, shift) in POINTER_SHIFT.iter().zip(shift) {
        shared.store(shift, Ordering::Relaxed);
    }
}

/// Logs what comes and goes on the client: every window shown or dropped, and which one has the
/// focus
fn trace_changes(client: &str, windows: &[LayoutWindow]) {
    type Shown = (BTreeMap<Window, String>, Window);
    static SHOWN: Mutex<BTreeMap<String, Shown>> = Mutex::new(BTreeMap::new());

    let now: BTreeMap<Window, String> = windows
        .iter()
        .map(|window| {
            let minimized = if window.state == "minimized" {
                ", minimized"
            } else {
                ""
            };
            let LayoutWindow {
                kind,
                title,
                process,
                ..
            } = window;
            let what = format!("{kind}{minimized} [{title}] of {process}");
            (window.hwnd, what)
        })
        .collect();
    let focused = windows
        .iter()
        .rfind(|window| window.focused)
        .map_or(Window::NONE, |window| window.hwnd);
    let mut shown = SHOWN.lock();
    let (before, focused_before) = shown.entry(client.into()).or_default();
    for (window, what) in &now {
        if !before.contains_key(window) {
            info!("Desk trace: layout + {window} {what}");
        }
    }
    for (window, what) in &*before {
        if !now.contains_key(window) {
            info!("Desk trace: layout - {window} {what}");
        }
    }
    if focused != *focused_before {
        info!(
            "Desk trace: layout focus {focused}{}",
            if focused == Window::NONE {
                " (none of the desk's)"
            } else {
                ""
            }
        );
    }
    *before = now;
    *focused_before = focused;
}

/// Everything visible on the client's desk right now, none while it isn't open
pub fn get(client: &str) -> Option<Layout> {
    static TRAYS_CHECKED: Mutex<Option<Instant>> = Mutex::new(None);

    adopt_new_windows(client);
    let (monitor, atlas_monitor, adopted, atlas, options) = {
        let desks = DESKS.lock();
        let desk = desks.get(client).filter(|desk| desk.open)?;
        (
            desk.find_monitor()?,
            desk.find_atlas_monitor(),
            desk.adopted.keys().copied().collect::<Vec<_>>(),
            desk.atlas.clone(),
            desk.options.clone(),
        )
    };
    // Explorer shows it again now and then (display changes, restarts)
    let check_trays = {
        let mut checked = TRAYS_CHECKED.lock();
        let due = checked.is_none_or(|at| at.elapsed() > Duration::from_secs(2));
        if due {
            *checked = Some(Instant::now());
        }
        due
    };
    if check_trays {
        for monitor in [Some(&monitor), atlas_monitor.as_ref()]
            .into_iter()
            .flatten()
        {
            hide_taskbar(monitor.handle);
        }
    }
    let desk = monitor.rect;
    let mut out = Layout {
        windows: list_windows(&desk, &adopted),
        ..Default::default()
    };
    let popups = hold_new_popups(&mut out.windows);
    let mut present = BTreeSet::new();
    for (z, window) in out.windows.iter_mut().enumerate() {
        window.z = z;
        if window.covers() {
            present.insert(window.hwnd);
            window.stable = paint::is_stable(window.hwnd, (window.rect[2], window.rect[3]));
        }
    }
    paint::retain(&present);
    if let Some(atlas) = atlas {
        let sources = list_sources(&out.windows, &popups, &options, &desk);
        let start = Instant::now();
        let drawn = atlas.sync(&sources);
        out.atlas_us = start.elapsed().as_micros() as u64;
        out.moved = drawn.moved;
        out.seq = drawn.seq;
        out.hard_repacks = drawn.hard_repacks;
        for (slot, scale) in drawn.slots {
            let window = out.windows.iter_mut().find(|w| w.hwnd == slot.window);
            if let Some(window) = window {
                window.slot = slot.rect;
                window.alpha_slot = slot.alpha;
                window.alpha_strips = slot.strips;
                window.pieces = slot.pieces;
                window.scale = scale;
            }
        }
    }
    show_secure_prompt(&mut out.windows, &desk, atlas_monitor.as_ref());
    trace_changes(client, &out.windows);
    let (cursor, clip) = read_cursor();
    out.cursor = cursor;
    // A window holding the pointer: the confinement inside the foreground
    // window, which is one of the desk's
    let foreground = Window::get_foreground();
    if let Some((clip, rect)) = clip.zip(foreground.get_rect())
        && clip.left >= rect.left - 2
        && clip.top >= rect.top - 2
        && clip.right <= rect.right + 2
        && clip.bottom <= rect.bottom + 2
        && out.windows.iter().any(|window| window.hwnd == foreground)
    {
        out.pointer_lock = Some(foreground);
    }
    let mut hash = DefaultHasher::new();
    for window in &out.windows {
        window.hash_visible(&mut hash);
    }
    (out.pointer_lock, out.seq, out.cursor).hash(&mut hash);
    out.etag = hash.finish().max(1);
    out.hold = hold::get_stats();
    // After the atlas took its slots
    out.ts = unsafe { (platform().get_video_clock)() };
    if let Some(desk) = DESKS.lock().get_mut(client) {
        desk.occupied = !out.windows.is_empty();
    }
    Some(out)
}
