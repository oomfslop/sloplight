//! The desks: one private virtual display per client that mirrors the client's screen. Host
//! windows the client streams are moved onto it at the position and z-order they have on the
//! client, and the client cuts one native window per host window out of the stream.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::Foundation::{GENERIC_ALL, POINT, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DF_ALLOWOTHERACCOUNTHOOK, GetThreadDesktop, HDESK,
    OpenInputDesktop, SetThreadDesktop,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos, GetSystemMetrics, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_MAXIMIZE, SW_RESTORE, SW_SHOWMINNOACTIVE, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement,
    WINDOWPLACEMENT_FLAGS, WS_CAPTION, WS_EX_TOOLWINDOW,
};

use super::atlas::Atlas;
use super::display::{
    Mode, VirtualDisplay, WorkAreaReserve, get_atlas_position, get_desk_position, get_monitor_dpi,
    hide_taskbar,
};
use super::paint::{self, Resize};
use super::window::{
    Monitor, Window, get_height, get_primary_monitor, get_width, get_workspace_offset, intersects,
    to_bounds,
};
use super::{hold, host, pins, tweaks};
use crate::lossless::enum_windows;
use crate::vdisplay::set_scale_percent;
use crate::{dhhost, sunshine_vd, virtual_display};

/// How the client wants its desk
#[derive(Clone, Default)]
pub struct Options {
    /// Windows other than the focused one (and its popups, dialogs) at 1/n of the frame rate
    pub unfocused_divisor: i32,
    /// Windows covered whole by others are not in the stream (the client keeps their last picture)
    pub skip_covered: bool,
    /// The atlas (what is streamed) at this size, 3840x2160 without one. Smaller saves bandwidth
    /// on slow links (fewer pixels to fill when windows change).
    pub atlas: (i32, i32),
    /// Background windows at lower quality: this much added to their quantizer (0-20)
    pub background_qp: i32,
    /// A quality ceiling: fewer bits for the same picture (no encode time added)
    pub efficient: bool,
    /// While nothing changes, a frame a second (not the minimum frame rate's repeats), and no
    /// blinking text cursor on the host
    pub quiet_idle: bool,
    /// No atlas: the session streams the desk itself (clients that show one window at a time,
    /// filling the screen: phones)
    pub direct: bool,
}

#[derive(Clone, Default, Serialize)]
pub struct DeskInfo {
    /// GDI device name ("\\.\DISPLAYn") of the desk, where the windows are
    pub display: String,
    /// The atlas display the session captures (thumbnails of the desk's windows), empty when the
    /// desk itself is streamed
    pub capture: String,
    /// The stream's resolution
    capture_size: [i32; 2],
    /// On the host's virtual screen: x, y, w, h
    rect: [i32; 4],
    pub fps: i32,
    dpi: i32,
}

/// The foreground window at the last look for new ones
#[derive(Clone, Default)]
pub struct Foreground {
    pub window: Window,
    /// Its frame, when it was on the desk
    pub frame: Option<RECT>,
    /// It was a menu or popup, not a window of its own
    pub popup: bool,
}

#[derive(Default)]
pub struct Desk {
    display: VirtualDisplay,
    /// What the session captures: thumbnails of the desk's windows
    atlas_display: VirtualDisplay,
    pub atlas: Option<Arc<Atlas>>,
    reserve: Option<WorkAreaReserve>,
    pub info: DeskInfo,
    /// The windows on it, with their frames' origins before
    pub adopted: BTreeMap<Window, (i32, i32)>,
    /// App windows anywhere on the host at the last look (new ones are adopted)
    pub seen: Option<BTreeSet<Window>>,
    pub seen_at: Option<Instant>,
    pub foreground: Foreground,
    /// A client is using it (else idle, kept for a while)
    pub open: bool,
    /// Windows were on it at the last layout
    pub occupied: bool,
    idle_generation: u32,
    pub options: Options,
}

impl Desk {
    pub fn find_monitor(&self) -> Option<Monitor> {
        Monitor::find(&self.display.device)
    }

    pub fn find_atlas_monitor(&self) -> Option<Monitor> {
        Monitor::find(&self.atlas_display.device)
    }
}

/// By client
pub static DESKS: Mutex<BTreeMap<String, Desk>> = Mutex::new(BTreeMap::new());

/// Live desk streams by client, and a number that changes as they come and go
static SESSIONS: Mutex<BTreeMap<String, (u32, u32)>> = Mutex::new(BTreeMap::new());

/// Added to where absolute pointer input goes while a secure-desktop prompt (UAC) is up: it is
/// shown where the client draws it, but is elsewhere
pub static POINTER_SHIFT: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];

/// The desktop a thread was on, returned to when dropped
pub struct EnteredDesktop {
    own: HDESK,
    input: HDESK,
}

impl Drop for EnteredDesktop {
    fn drop(&mut self) {
        unsafe {
            if SetThreadDesktop(self.own).is_ok() {
                let _ = CloseDesktop(self.input);
            }
        }
    }
}

/// Puts this thread on the desktop that gets the input (with a UAC prompt up, the secure one)
pub fn enter_input_desktop() -> Option<EnteredDesktop> {
    let own = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    let access = DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0);
    let input = match unsafe { OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, false, access) } {
        Ok(input) => input,
        Err(e) => {
            error!("Failed to Open Input Desktop [0x{:x}]", e.code().0 & 0xffff);
            return None;
        }
    };
    if let Err(e) = unsafe { SetThreadDesktop(input) } {
        error!(
            "Failed to sync desktop to thread [0x{:x}]",
            e.code().0 & 0xffff
        );
        let _ = unsafe { CloseDesktop(input) };
        return None;
    }
    Some(EnteredDesktop { own, input })
}

/// Puts the window's frame (DWM bounds, without the invisible resize borders) at x, y and gives it
/// the size in the same step: a resize from the left or top never shows the window shifted
pub fn move_frame(window: Window, (x, y): (i32, i32), size: Option<(i32, i32)>, posted: bool) {
    let size = size.filter(|(w, h)| *w > 0 && *h > 0);
    if window.is_minimized() {
        // Minimized: where it comes back when restored is what moves (moving
        // the minimized window itself leaves that on a desk display that may
        // be gone by then: restored off every screen). The placement is in
        // workspace coordinates (the primary display's work area) and of the
        // whole window, about the invisible borders larger than the frame.
        let Some(mut placement) = window.get_placement() else {
            return;
        };
        let offset = if window.get_ex_style().contains(WS_EX_TOOLWINDOW) {
            POINT::default()
        } else {
            get_workspace_offset()
        };
        let border = 7 * window.get_dpi() as i32 / 96;
        let normal = &mut placement.rcNormalPosition;
        let (w, h) = size.map_or((get_width(normal), get_height(normal)), |(w, h)| {
            (w + 2 * border, h + border)
        });
        normal.left = x - border - offset.x;
        normal.top = y - offset.y;
        normal.right = normal.left + w;
        normal.bottom = normal.top + h;
        placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
        placement.flags = WINDOWPLACEMENT_FLAGS(0);
        let _ = unsafe { SetWindowPlacement(window.into(), &placement) };
        return;
    }
    let (mut left, mut top, mut extra_w, mut extra_h) = (0, 0, 0, 0);
    if let Some((frame, rect)) = window.get_dwm_frame().zip(window.get_rect()) {
        left = frame.left - rect.left;
        top = frame.top - rect.top;
        extra_w = get_width(&rect) - get_width(&frame);
        extra_h = get_height(&rect) - get_height(&frame);
    }
    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
    if size.is_none() {
        flags |= SWP_NOSIZE;
    }
    if posted {
        flags |= SWP_ASYNCWINDOWPOS;
    }
    let (w, h) = size.map_or((0, 0), |(w, h)| (w + extra_w, h + extra_h));
    window.set_position(None, [x - left, y - top, w, h], flags);
}

/// A window that crosses to a display of another DPI gets WM_DPICHANGED with a suggested, scaled
/// frame; some apps (Explorer) take it, some (Notepad) rescale their content but keep the frame.
/// Once the move has settled, gives the ones that kept it the scaled frame, as a monitor drag
/// would have. Off this thread: the window may be slow.
fn settle_dpi_change(window: Window, frame_before: RECT) {
    let before = window.get_dpi();
    thread::spawn(move || {
        // The move is posted; wait for the window to be on the other DPI
        let mut after = before;
        for _ in 0..20 {
            sleep(Duration::from_millis(100));
            if !window.exists() {
                return;
            }
            after = window.get_dpi();
            if after != before {
                break;
            }
        }
        if before == 0 || after == 0 || after == before || window.is_minimized() {
            debug!("Desk: window {window} dpi {before} -> {after}, nothing to settle");
            return;
        }
        // Let it answer WM_DPICHANGED first
        sleep(Duration::from_millis(200));
        let Some((frame, rect)) = window.get_frame().zip(window.get_rect()) else {
            return;
        };
        let (w, h) = (get_width(&frame), get_height(&frame));
        let (w_before, h_before) = (get_width(&frame_before), get_height(&frame_before));
        if w_before <= 0
            || h_before <= 0
            || (w - w_before).abs() > w_before / 20
            || (h - h_before).abs() > h_before / 20
        {
            // It rescaled itself
            return;
        }
        let scale =
            |size: i32| (f64::from(size) * f64::from(after) / f64::from(before)).round() as i32;
        let (new_w, new_h) = (scale(get_width(&rect)), scale(get_height(&rect)));
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        window.set_position(None, [0, 0, new_w, new_h], flags);
        info!(
            "Desk: window {window} kept its frame across {before}->{after} dpi; resized {w}x{h} -> {new_w}x{new_h}"
        );
    });
}

/// A window leaves the desk for a place on another display: at the size its DPI there gives it.
/// Maximized on the desk, it is moved as its normal self and maximized where it lands (moved as
/// it is, it stays "maximized" at a size that fills nothing, and comes back on the desk when
/// restored).
fn send_home(window: Window, home: (i32, i32)) {
    let maximized = window.is_maximized();
    if maximized {
        window.show(SW_RESTORE);
    }
    if !window.is_minimized()
        && let Some(frame) = window.get_frame()
    {
        settle_dpi_change(window, frame);
    }
    move_frame(window, home, None, true);
    if maximized {
        // Queued after the move, which goes through the window's thread too
        window.show_async(SW_MAXIMIZE);
    }
}

/// Where a window goes when the desk lets go of it: where it was before it came to the desk, or,
/// for one that never was anywhere else (it opened on the desk), the same place on the primary
/// display
fn find_home(frame: &RECT, desk: &RECT) -> (i32, i32) {
    if !intersects(frame, desk) {
        return (frame.left, frame.top);
    }
    let work = get_primary_monitor().rcWork;
    let fit = |offset: i32, room: i32| offset.clamp(0, room.max(0));
    (
        work.left + fit(frame.left - desk.left, get_width(&work) - get_width(frame)),
        work.top + fit(frame.top - desk.top, get_height(&work) - get_height(frame)),
    )
}

/// Removes a desk's display once it has been idle long enough
fn schedule_idle_removal(client: &str, generation: u32) {
    let client = client.to_owned();
    thread::spawn(move || {
        sleep(Duration::from_mins(10));
        let mut desk = {
            let mut desks = DESKS.lock();
            if desks
                .get(&client)
                .is_none_or(|desk| desk.open || desk.idle_generation != generation)
            {
                return;
            }
            desks.remove(&client).unwrap_or_default()
        };
        desk.atlas_display.remove();
        if desk.display.remove() {
            info!("Desk: removed the idle display of client {client}");
        } else {
            warn!("Desk: failed to remove the idle display of client {client}");
        }
    });
}

/// The shell keeps the work area of app bars that aren't removed before the process ends
pub fn release_work_areas() {
    for desk in DESKS.lock().values_mut() {
        desk.reserve = None;
    }
}

/// Makes sure the client's desk exists with this size (host px), refresh rate and DPI; creates or
/// retunes the display, which takes a few seconds the first time
pub fn open(
    client: &str,
    w: i32,
    h: i32,
    fps: i32,
    dpi: i32,
    options: Options,
) -> Option<DeskInfo> {
    rescue_stranded_windows();
    // The client's screen; the mode may be larger
    let shown = ((w & !1).max(640), (h & !1).max(480));
    let mut mode = Mode {
        w: shown.0,
        h: shown.1,
        fps: fps.clamp(24, 240),
    };
    let mut dpi = dpi.clamp(96, 384);
    // SudoVDA (or a Sunshine driver with requested resolutions) makes displays
    // of exactly the size asked for; otherwise the driver's catalog decides.
    let sudovda = virtual_display::open_sudovda_for_desks();
    let custom = sudovda || dhhost::uses_sunshine_driver() && sunshine_vd::supports_catalog();
    if options.direct && sudovda {
        // Windows offers no scale that leaves the desktop smaller than about
        // 1100x600 points (a phone's 1440 px tall screen: 225% at most). A
        // display large enough for the scale asked for gets it; the client is
        // shown its top-left corner (the stream is cut, not scaled) and the
        // work area is kept to that corner, so windows stay where it sees them.
        let scale = dpi * 100 / 96;
        let get_room = |points: i32| (points * scale / 100 + 7) / 8 * 8;
        mode.w = mode.w.max(get_room(1104));
        mode.h = mode.h.max(get_room(640));
        if (mode.w, mode.h) != shown {
            info!(
                "Desk: {}x{} for {scale}%, the client sees {}x{}",
                mode.w, mode.h, shown.0, shown.1
            );
        }
    }
    let mut desks = DESKS.lock();
    let mut desk = desks.remove(client).unwrap_or_default();
    let created = create_displays(client, &mut desk, &mut mode, &options, custom, sudovda);
    let Some(atlas_mode) = created else {
        desk.atlas_display.remove();
        desk.display.remove();
        return None;
    };
    desk.options = Options {
        unfocused_divisor: options.unfocused_divisor.clamp(1, 16),
        background_qp: options.background_qp.clamp(0, 20),
        ..options
    };
    desk.open = true;
    // The scale can only be set on an attached display; apply it now and
    // wait for it to show, then report what the desk really runs at.
    let mut actual_dpi = dpi;
    if get_monitor_dpi(&desk.display.device) != dpi && !desk.display.monitor_path.is_empty() {
        let scale = (dpi * 100 / 96) as u32;
        let set = set_scale_percent(&desk.display.monitor_path, scale);
        info!(
            "Desk: scale {scale}% requested: found={} applied={} current={} recommended={} max={} status={}",
            i32::from(set.target_found),
            i32::from(set.applied),
            set.current_percent,
            set.recommended_percent,
            set.max_percent,
            set.status
        );
        if !set.applied && set.max_percent > 0 && set.max_percent < scale {
            // More than Windows takes at this size: the most it does
            dpi = (set.max_percent * 96 / 100) as i32;
            actual_dpi = dpi;
            let set = set_scale_percent(&desk.display.monitor_path, set.max_percent);
            info!(
                "Desk: scale {}% (Windows' largest here) applied={} current={}",
                set.requested_percent,
                i32::from(set.applied),
                set.current_percent
            );
        }
    }
    for attempt in 0..30 {
        let actual = get_monitor_dpi(&desk.display.device);
        if actual == dpi {
            break;
        }
        if attempt == 29 && actual > 0 {
            warn!("Desk: asked for {dpi} dpi, the display runs at {actual}");
            actual_dpi = actual;
        }
        sleep(Duration::from_millis(100));
    }
    // The atlas may have shifted the layout
    let monitor = desk.find_monitor();
    let rect = monitor
        .as_ref()
        .map_or_else(RECT::default, |monitor| monitor.rect);
    if let Some(monitor) = monitor {
        hide_taskbar(monitor.handle);
        WorkAreaReserve::update(&mut desk.reserve, monitor.rect, shown);
    }
    desk.info = DeskInfo {
        display: desk.display.device.clone(),
        capture: desk.atlas_display.device.clone(),
        capture_size: atlas_mode.map_or([get_width(&rect), get_height(&rect)], |mode| {
            [mode.w, mode.h]
        }),
        rect: to_bounds(&rect),
        fps: mode.fps,
        dpi: actual_dpi,
    };
    if let Some(monitor) = desk.find_atlas_monitor() {
        hide_taskbar(monitor.handle);
        if desk
            .atlas
            .as_ref()
            .is_none_or(|atlas| atlas.monitor != monitor.rect)
        {
            desk.atlas = None;
            desk.atlas = Some(Arc::new(Atlas::start(monitor.rect)));
        }
    }
    hold::set_background_qp(desk.options.background_qp);
    tweaks::set_wanted(Some(desk.options.quiet_idle));
    info!(
        "Desk: open {} {}x{}@{} at {actual_dpi} dpi{}, {}",
        desk.info.display,
        desk.info.rect[2],
        desk.info.rect[3],
        mode.fps,
        if custom {
            " (exact mode)"
        } else {
            " (catalog mode)"
        },
        if desk.options.direct {
            "streamed directly".into()
        } else {
            format!("atlas {}", desk.info.capture)
        }
    );
    let info = desk.info.clone();
    desks.insert(client.into(), desk);
    Some(info)
}

/// The desk's display and its atlas, whose mode is returned (none when the desk is streamed as it
/// is); none when either can't be had
fn create_displays(
    client: &str,
    desk: &mut Desk,
    mode: &mut Mode,
    options: &Options,
    custom: bool,
    sudovda: bool,
) -> Option<Option<Mode>> {
    desk.display.ensure(
        &format!("sloplight-desk-{client}"),
        "the desk",
        mode,
        custom,
        sudovda,
        &desk.atlas_display.device,
        get_desk_position,
    )?;
    if options.direct {
        // One that is left from an earlier open goes
        desk.atlas_display.remove();
        desk.atlas = None;
        return Some(None);
    }
    // The atlas, what the session streams: 3840x2160 whatever the desk, or
    // smaller where the client asks (a slow link, windows drawn at 1x). No
    // larger: that is what the client's hardware decoder keeps up with at
    // 120 fps (measured on Apple silicon: 4096x2304 decodes in 12 ms instead
    // of 8 and adds ~2 ms glass to glass; taller shapes like 3056x2704 drop to
    // software decoding, ~80 ms). With a catalog the desk's mode, which is
    // 3840x2160 here too.
    let mut atlas_mode = *mode;
    if custom {
        let (w, h) = options.atlas;
        (atlas_mode.w, atlas_mode.h) = if w > 0 && h > 0 {
            ((w & !1).clamp(1280, 3840), (h & !1).clamp(720, 2160))
        } else {
            (3840, 2160)
        };
    }
    let want = atlas_mode;
    let created = desk.atlas_display.ensure(
        &format!("sloplight-atlas-{client}"),
        "the atlas",
        &mut atlas_mode,
        custom,
        sudovda,
        &desk.display.device,
        get_atlas_position,
    );
    if created.is_none() || (atlas_mode.w, atlas_mode.h) != (want.w, want.h) {
        warn!(
            "Desk: no atlas display at {}x{} (got {}x{})",
            want.w, want.h, atlas_mode.w, atlas_mode.h
        );
        return None;
    }
    Some(Some(atlas_mode))
}

/// The options the client's desk was opened with
pub fn get_options(client: &str) -> Option<Options> {
    DESKS.lock().get(client).map(|desk| desk.options.clone())
}

/// The client's desk while it is open
pub fn get(client: &str) -> Option<DeskInfo> {
    let mut desks = DESKS.lock();
    let desk = desks.get_mut(client).filter(|desk| desk.open)?;
    let rect = desk.find_monitor()?.rect;
    desk.info.rect[..2].copy_from_slice(&[rect.left, rect.top]);
    Some(desk.info.clone())
}

/// Where absolute pointer input for this client's desk session goes: the desk's origin relative
/// to the virtual screen's (the session captures the atlas, of the same size)
pub fn get_input_origin(client: &str) -> Option<(i32, i32)> {
    let rect = DESKS.lock().get(client)?.find_monitor()?.rect;
    let (x, y) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    Some((rect.left - x, rect.top - y))
}

pub fn start_session(client: &str) {
    let mut sessions = SESSIONS.lock();
    let (live, generation) = sessions.entry(client.into()).or_default();
    *live += 1;
    *generation = generation.wrapping_add(1);
}

/// When the last stream ends and none starts again within a short grace period (reconnects), the
/// desk is closed: windows never stay stranded on a display nobody sees
pub fn end_session(client: String) {
    let ended = {
        let mut sessions = SESSIONS.lock();
        let (live, generation) = sessions.entry(client.clone()).or_default();
        *live = live.saturating_sub(1);
        if *live > 0 {
            return;
        }
        *generation = generation.wrapping_add(1);
        *generation
    };
    thread::spawn(move || {
        sleep(Duration::from_secs(20));
        if SESSIONS.lock().get(&client) != Some(&(0, ended)) {
            return;
        }
        info!("Desk: no stream for client {client} since 20 s; closing its desk");
        close(&client);
    });
}

/// Visible top-level windows on the desk (the desk's own taskbar aside), then the minimized ones
/// that come back on it when restored
fn list_windows_on(desk: &RECT) -> (Vec<Window>, Vec<Window>) {
    let (mut shown, mut minimized) = (Vec::new(), Vec::new());
    enum_windows(|window| {
        let window = Window::from(window);
        if !window.is_visible() {
            return true;
        }
        if window.is_minimized()
            && window
                .get_restored_rect()
                .is_some_and(|rect| intersects(&rect, desk))
        {
            minimized.push(window);
        }
        if !window.is_cloaked()
            && !matches!(
                &window.get_class()[..],
                "Shell_SecondaryTrayWnd" | "Shell_TrayWnd"
            )
            && !window.is_ours()
            && window
                .get_frame()
                .is_some_and(|frame| intersects(&frame, desk))
        {
            shown.push(window);
        }
        true
    });
    (shown, minimized)
}

/// Puts every adopted window back and lets the display go idle (it is removed after ten minutes
/// without a desk)
pub fn close(client: &str) {
    pins::unpin(client);
    for shift in &POINTER_SHIFT {
        shift.store(0, Ordering::Relaxed);
    }
    let mut desks = DESKS.lock();
    let Some(desk) = desks.get_mut(client) else {
        return;
    };
    for (window, home) in &desk.adopted {
        if window.exists() {
            send_home(*window, *home);
        }
    }
    // Everything else still on the desk (dialogs and windows that opened
    // there) goes to the primary display: nothing stays on a display nobody sees
    if let Some(Monitor { rect, .. }) = desk.find_monitor() {
        let (shown, minimized) = list_windows_on(&rect);
        for window in shown {
            if !desk.adopted.contains_key(&window)
                && let Some(frame) = window.get_frame()
            {
                send_home(window, find_home(&frame, &rect));
                info!("Desk: moved {window} to the primary display");
            }
        }
        // Minimized ones too, or they come back off every screen once the desk is gone
        for window in minimized {
            if desk.adopted.contains_key(&window) {
                continue;
            }
            let Some(placement) = window.get_placement() else {
                continue;
            };
            let normal = placement.rcNormalPosition;
            let (left, top) = (rect.left + 1, rect.top + 1);
            let frame = RECT {
                left,
                top,
                right: left + get_width(&normal),
                bottom: top + get_height(&normal),
            };
            let (x, y) = find_home(&frame, &rect);
            move_frame(window, (x + 64, y + 64), None, true);
            info!(
                "Desk: minimized {} comes back on the primary display now",
                window.describe()
            );
        }
    }
    desk.adopted.clear();
    desk.reserve = None;
    desk.atlas = None;
    desk.open = false;
    desk.idle_generation = desk.idle_generation.wrapping_add(1);
    schedule_idle_removal(client, desk.idle_generation);
    if !desks.values().any(|desk| desk.open) {
        tweaks::set_wanted(None);
    }
}

/// Windows left where a desk was (the service stopped while windows were streamed, a crash): back
/// onto the primary display. At startup and when a desk opens.
pub fn rescue_stranded_windows() {
    // Where desks go: below or right of every display there is (a window
    // parked at -32000, or hidden at negative places on purpose, stays)
    let monitors = Monitor::list();
    let right = monitors.iter().map(|m| m.rect.right).max().unwrap_or(0);
    let bottom = monitors.iter().map(|m| m.rect.bottom).max().unwrap_or(0);
    let mut stranded = Vec::new();
    enum_windows(|window| {
        let window = Window::from(window);
        if !window.is_visible()
            || window.is_cloaked()
            || window.get_ex_style().contains(WS_EX_TOOLWINDOW)
            || window.is_ours()
        {
            return true;
        }
        let rect = if window.is_minimized() {
            window.get_restored_rect()
        } else {
            window.get_frame()
        };
        if let Some(rect) = rect
            && get_width(&rect) >= 100
            && get_height(&rect) >= 50
            && unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_invalid()
            && (rect.top >= bottom - 8 || rect.left >= right - 8)
        {
            stranded.push((window, rect));
        }
        true
    });
    let work = get_primary_monitor().rcWork;
    for (index, (window, rect)) in stranded.into_iter().enumerate() {
        let offset = 64 + 48 * index as i32;
        let fit = |room: i32| offset.min(room.max(0));
        let x = work.left + fit(get_width(&work) - get_width(&rect));
        let y = work.top + fit(get_height(&work) - get_height(&rect));
        send_home(window, (x, y));
        info!(
            "Desk: {} was left off every display (where a desk was); moved to the primary display",
            window.describe()
        );
    }
}

/// Moves a host window onto the desk at desk-relative x, y, with the size if it is given; its
/// original place is remembered and restored by release and close
pub fn adopt(client: &str, window: Window, [x, y, w, h]: [i32; 4]) -> bool {
    if !window.exists() {
        return false;
    }
    let mut desks = DESKS.lock();
    let Some(desk) = desks.get(client).filter(|desk| desk.open) else {
        return false;
    };
    let Some(Monitor { rect, .. }) = desk.find_monitor() else {
        return false;
    };
    let (desk_w, desk_h) = (get_width(&rect), get_height(&rect));
    if desk.adopted.contains_key(&window) {
        // Already on the desk: a plain move, as far off its edges as the Mac
        // lets a window go (a window flicked aside), so both keep agreeing on
        // where it is. Nothing borders the desk but above; a sliver stays on
        // it so it remains the window's display.
        let (mut x, mut y) = (x, y);
        if let Some(frame) = window.get_frame() {
            let first = -(if w > 0 { w } else { get_width(&frame) } - 8);
            x = x.clamp(first, first.max(desk_w - 8));
            y = y.clamp(0, (desk_h - 8).max(0));
        }
        let at = (rect.left.saturating_add(x), rect.top.saturating_add(y));
        if w > 0 && h > 0 {
            // A resize from the left or top: in step with the app's painting
            let resize = Resize {
                at: Some(at),
                size: (w, h),
            };
            paint::resize(window, resize);
        } else {
            move_frame(window, at, None, true);
        }
        return true;
    }
    info!("Desk trace: adopting {} at {x},{y}", window.describe());
    // Taken from another client's desk (a phone's workspace): that desk lets
    // it go, its pins too (or the phone's guard would pull it back), and its
    // home stays the one it had before that desk took it
    let mut earlier_home = None;
    for desk in desks.values_mut() {
        earlier_home = desk.adopted.remove(&window).or(earlier_home);
    }
    if earlier_home.is_some() {
        pins::forget(window);
    }
    if window.is_minimized() {
        window.show(SW_RESTORE);
    }
    // Maximized elsewhere: maximized on the desk (moved as its normal self).
    // Not when a phone's workspace maximized it: that was the phone's doing,
    // the window comes as its normal self.
    let maximized = window.is_maximized();
    if maximized {
        window.show(SW_RESTORE);
    }
    let Some(frame) = window.get_frame() else {
        return false;
    };
    // A window first seen on the desk itself (it opened there, or is parked
    // past its edge mid-drag) has no home elsewhere: the primary display
    let home = earlier_home.unwrap_or_else(|| find_home(&frame, &rect));
    let Some(desk) = desks.get_mut(client) else {
        return false;
    };
    desk.adopted.insert(window, home);
    let device = desk.display.device.clone();
    settle_dpi_change(window, frame);
    // First time: keep it inside the desk
    let x = x.min(desk_w - get_width(&frame).min(desk_w)).max(0);
    let y = y.min(desk_h - get_height(&frame).min(desk_h)).max(0);
    move_frame(window, (rect.left + x, rect.top + y), None, true);
    if maximized && earlier_home.is_none() {
        // Queued after the move, which goes through the window's thread too
        window.show_async(SW_MAXIMIZE);
        return true;
    }
    thread::spawn(move || fit_into_work_area(window, &device));
    true
}

/// Coming from a display of another DPI a window is resized once it is here: then it goes back
/// inside what the client shows (the work area), made smaller if it has outgrown it, as macOS
/// keeps windows within the screen
fn fit_into_work_area(window: Window, device: &str) {
    for _ in 0..8 {
        sleep(Duration::from_millis(150));
        let (Some(Monitor { work, .. }), Some(frame)) = (Monitor::find(device), window.get_frame())
        else {
            return;
        };
        let (w, h) = (get_width(&frame), get_height(&frame));
        let (work_w, work_h) = (get_width(&work), get_height(&work));
        let shrinks = w > work_w || h > work_h;
        if shrinks
            || frame.right > work.right
            || frame.bottom > work.bottom
            || frame.left < work.left
            || frame.top < work.top
        {
            let (w, h) = (w.min(work_w), h.min(work_h));
            let x = frame.left.clamp(work.left, work.right - w);
            let y = frame.top.clamp(work.top, work.bottom - h);
            move_frame(window, (x, y), shrinks.then_some((w, h)), true);
            if !shrinks {
                return;
            }
        }
    }
}

fn find_open_desk(client: &str) -> Option<Monitor> {
    DESKS
        .lock()
        .get(client)
        .filter(|desk| desk.open)?
        .find_monitor()
}

/// Stacks the desk's windows in this order, top-most first (the client's window order is the
/// truth); with focus, the first one is activated
pub fn order(client: &str, top_first: &[Window], focus: bool) -> bool {
    let Some(Monitor { rect: desk, .. }) = find_open_desk(client) else {
        return false;
    };
    let windows: Vec<Window> = top_first
        .iter()
        .copied()
        // Only windows on the desk; DeferWindowPos would wait for a hung one
        .filter(|window| {
            window.exists()
                && window
                    .get_rect()
                    .is_some_and(|rect| intersects(&rect, &desk))
                && !window.is_hung()
        })
        .collect();
    let Some(&top) = windows.first() else {
        return false;
    };
    // The client is the active app: its front window gets the focus in the
    // same step, so the host never shows the new order with the old focus.
    // (Unless it, a popup of it or its thread's menu has it already: a
    // click got there first, and activating again would close its menu.
    // Another window of its thread is not that: the windows of Windows
    // Terminal, File Explorer or a browser share one thread.)
    if focus {
        let foreground = Window::get_foreground();
        let has_focus = foreground != Window::NONE
            && (foreground == top
                || host::get_root_owner(foreground) == top
                || (foreground.get_process().1 == top.get_process().1
                    && !foreground.get_style().contains(WS_CAPTION)
                    && !foreground.is_minimized()));
        if !has_focus {
            host::activate(top);
        }
    }
    if windows.len() < 2 {
        return true;
    }
    // One batch, each window right below the one before it. The front one
    // is not moved: raising a window above the foreground one is refused
    // to a background process, and only the order among the desk's own
    // windows matters (the desk is a display of its own). Separate
    // SetWindowPos calls on windows of different threads applied in any
    // order and could leave the stack half done.
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    let stacked = unsafe { BeginDeferWindowPos(windows.len() as i32 - 1) }
        .and_then(|batch| {
            windows.windows(2).try_fold(batch, |batch, pair| {
                let (above, window) = (pair[0].into(), pair[1].into());
                unsafe { DeferWindowPos(batch, window, Some(above), 0, 0, 0, 0, flags) }
            })
        })
        .and_then(|batch| unsafe { EndDeferWindowPos(batch) });
    if let Err(e) = stacked {
        info!("App desk: stacking failed ({})", e.code().0 & 0xffff);
        return false;
    }
    true
}

/// Out of the way while the client drags it: just past the desk's right edge, beyond what any
/// client window shows. Adopting puts it back.
pub fn park(client: &str, window: Window) -> bool {
    let Some(Monitor { rect: desk, .. }) = find_open_desk(client) else {
        return false;
    };
    let Some(frame) = window.get_frame().filter(|_| window.exists()) else {
        return false;
    };
    // 8 px stay on the desk so Windows keeps it on this display
    let y = frame.top.clamp(desk.top, desk.bottom - 8);
    move_frame(window, (desk.right - 8, y), None, true);
    true
}

/// Gives a window on the desk this frame size, in step with its painting (the next resize waits
/// until it has drawn this one; only the newest waiting one is applied)
pub fn resize(client: &str, window: Window, size: (i32, i32)) -> bool {
    if !window.exists() || size.0 <= 0 || size.1 <= 0 {
        return false;
    }
    if !DESKS
        .lock()
        .get(client)
        .is_some_and(|desk| desk.open && desk.adopted.contains_key(&window))
    {
        return false;
    }
    paint::resize(window, Resize { at: None, size });
    true
}

pub fn release(client: &str, window: Window) -> bool {
    info!("Desk trace: releasing {}", window.describe());
    let mut desks = DESKS.lock();
    let home = desks
        .get_mut(client)
        .and_then(|desk| desk.adopted.remove(&window));
    if let Some(home) = home
        && window.exists()
    {
        send_home(window, home);
    }
    home.is_some()
}

/// A phone's workspaces: the front windows (left to right, or top to bottom on a tall desk) are
/// laid out on the desk, one maximized or several in equal columns (rows when the desk is taller
/// than wide), and can't be moved, resized or minimized by hand; the back ones (other workspaces)
/// can't be moved. No front and no back: nothing pinned.
pub fn pin(client: &str, front: &[Window], back: &[Window]) -> bool {
    let (desk, work) = {
        let desks = DESKS.lock();
        let Some(desk) = desks.get(client).filter(|desk| desk.open) else {
            return false;
        };
        desk.find_monitor()
            .map_or_else(Default::default, |monitor| (monitor.rect, monitor.work))
    };
    pins::pin(client, desk, work, front, back);
    true
}
