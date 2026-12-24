//! A phone's workspaces, held as they are by the host.
//!
//! The windows in front (one, maximized, or up to a few side by side in columns of the desk's
//! work area) can't be moved, resized, minimized or (un)maximized by hand, and the other
//! workspaces' windows can't be moved. Kept from Windows' own events, so what a person does on
//! the host is undone at once, with no round trip to the phone.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use log::info;
use parking_lot::Mutex;
use windows::Win32::Foundation::{GetLastError, HWND, RECT};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, DispatchMessageW, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, GetMessageW,
    MSG, OBJID_WINDOW, SET_WINDOW_POS_FLAGS, SW_MAXIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetTimer, TranslateMessage,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CANCELMODE, WM_TIMER, WS_THICKFRAME,
};

use super::state::enter_input_desktop;
use super::window::{Window, get_height, get_width, is_empty};

/// The workspaces of one client
struct Workspaces {
    /// Left to right
    front: Vec<Window>,
    back: BTreeSet<Window>,
    /// The desk display, where the front windows belong
    desk: RECT,
    /// Its work area (the part the phone shows)
    work: RECT,
}

/// The last correction sent to a window
#[derive(Clone, Copy, PartialEq)]
enum Correction {
    Maximize,
    Restore,
    Place(RECT),
}

struct Pins {
    /// By client
    workspaces: BTreeMap<String, Workspaces>,
    /// Pinned windows in a move/size loop now
    moving: BTreeSet<Window>,
    /// Corrections of one window lately, since when and how many: one that won't take its place
    /// (a minimum size wider than its column) is left as it is, not fought
    corrections: BTreeMap<Window, (Instant, u32)>,
    /// The frame each front window was last asked to take
    asked: BTreeMap<Window, RECT>,
    /// Heights windows wouldn't go under (a minimum size, as Calculator has), so they are given
    /// that height the first time on later layouts
    min_heights: BTreeMap<Window, i32>,
    /// The last correction sent to each window, and when: the events that come before the window
    /// has done it are not more reasons to correct
    pending: BTreeMap<Window, (Correction, Instant)>,
}

static PINS: Mutex<Pins> = Mutex::new(Pins {
    workspaces: BTreeMap::new(),
    moving: BTreeSet::new(),
    corrections: BTreeMap::new(),
    asked: BTreeMap::new(),
    min_heights: BTreeMap::new(),
    pending: BTreeMap::new(),
});
/// Whether any window is pinned: the guard's hooks see every window that moves
static PINNING: AtomicBool = AtomicBool::new(false);

/// Where a front window belongs
struct Place {
    desk: RECT,
    /// Its frame (its column or row, or the work area alone)
    target: RECT,
    /// Windows in front
    tiles: usize,
}

enum Role {
    Front(Place),
    Back,
}

fn get_role(window: Window) -> Option<Role> {
    let pins = PINS.lock();
    pins.workspaces.values().find_map(|workspaces| {
        let Some(index) = workspaces.front.iter().position(|front| *front == window) else {
            return workspaces.back.contains(&window).then_some(Role::Back);
        };
        let tiles = workspaces.front.len();
        let work = workspaces.work;
        let (w, h) = (get_width(&work), get_height(&work));
        let split =
            |from: i32, length: i32, index: usize| from + length * index as i32 / tiles as i32;
        // Side by side on a wide desk, one above the other on a tall one (a phone held upright)
        let target = if w >= h {
            RECT {
                left: split(work.left, w, index),
                right: split(work.left, w, index + 1),
                ..work
            }
        } else {
            RECT {
                top: split(work.top, h, index),
                bottom: split(work.top, h, index + 1),
                ..work
            }
        };
        Some(Role::Front(Place {
            desk: workspaces.desk,
            target,
            tiles,
        }))
    })
}

/// Whether this very correction wasn't just sent (the window is on it); it is then remembered as
/// sent
fn is_new_correction(window: Window, correction: Correction) -> bool {
    let mut pins = PINS.lock();
    let now = Instant::now();
    let pending = pins.pending.get(&window);
    if pending
        .is_some_and(|(last, at)| *last == correction && now - *at < Duration::from_millis(400))
    {
        return false;
    }
    pins.pending.insert(window, (correction, now));
    true
}

/// False when the window was put back too often just now (logged once)
fn may_correct(window: Window) -> bool {
    let count = {
        let mut pins = PINS.lock();
        let now = Instant::now();
        let (since, count) = pins.corrections.entry(window).or_insert((now, 0));
        if now - *since > Duration::from_secs(3) {
            (*since, *count) = (now, 0);
        }
        *count += 1;
        *count
    };
    // Its title is asked of the window: not with the lock held
    if count == 7 {
        info!(
            "Desk: {} won't take its place; left as it is",
            window.describe()
        );
    }
    count < 7
}

/// Puts a front window back in its place: alone, maximized when it can be; side by side, its
/// column (a fixed-size one at its column's corner)
fn keep_front(window: Window, place: &Place) {
    if !window.exists() || window.is_minimized() {
        return;
    }
    let Some(rect) = window.get_rect() else {
        return;
    };
    let (x, y) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    let desk = &place.desk;
    let on_desk =
        is_empty(desk) || (x >= desk.left && x < desk.right && y >= desk.top && y < desk.bottom);
    let sizable = window.get_style().contains(WS_THICKFRAME);
    let maximized = window.is_maximized();
    let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    if place.tiles <= 1 && sizable {
        if on_desk && (maximized || !is_new_correction(window, Correction::Maximize))
            || !may_correct(window)
        {
            return;
        }
        if !on_desk {
            // Taken to another display (Win+Shift+arrow): maximized on the desk again
            info!("Desk: {} left the desk; back in front", window.describe());
            if maximized {
                window.show_async(SW_RESTORE);
            }
            window.set_position(None, [desk.left, desk.top, 0, 0], flags | SWP_NOSIZE);
        }
        window.show_async(SW_MAXIMIZE);
        return;
    }
    if maximized {
        // Maximized in a column: restored first, the move that follows brings it here
        if is_new_correction(window, Correction::Restore) && may_correct(window) {
            window.show_async(SW_RESTORE);
        }
        return;
    }
    let frame = window.get_dwm_frame().unwrap_or(rect);
    let is_close = |a: i32, b: i32| (a - b).abs() <= 2;
    let mut want = place.target;
    let mut resizes = sizable;
    let (height, target_height) = (get_height(&frame), get_height(&want));
    let (asked, min_height) = {
        let mut pins = PINS.lock();
        let asked = pins.asked.get(&window) == Some(&want);
        // Where and as wide as it was asked: this is its answer to that, not an older move
        let took_width = is_close(frame.left, want.left)
            && is_close(frame.top, want.top)
            && is_close(frame.right, want.right);
        if asked && sizable && took_width && height > target_height + 2 {
            pins.min_heights.insert(window, height);
        }
        (asked, pins.min_heights.get(&window).copied().unwrap_or(0))
    };
    // Taller than the desk shows, and it won't be smaller: that height, the bottom on the desk's
    // bottom, so all of what is in it shows and only some of its title bar is cut
    if sizable && min_height > target_height {
        want.top = want.bottom - min_height;
    } else if !sizable && height > target_height + 2 {
        want.top = want.bottom - height;
    }
    if asked && sizable && get_width(&frame) > get_width(&want) + 2 {
        // Wider than its column, as wide as it can be
        resizes = false;
        want.top = want.bottom - height;
    }
    let in_place = is_close(frame.left, want.left)
        && is_close(frame.top, want.top)
        && (!resizes || (is_close(frame.right, want.right) && is_close(frame.bottom, want.bottom)));
    if in_place || !is_new_correction(window, Correction::Place(want)) || !may_correct(window) {
        return;
    }
    if resizes {
        PINS.lock().asked.insert(window, want);
    }
    let (left, top) = (frame.left - rect.left, frame.top - rect.top);
    let (right, bottom) = (rect.right - frame.right, rect.bottom - frame.bottom);
    let bounds = [
        want.left - left,
        want.top - top,
        get_width(&want) + left + right,
        get_height(&want) + top + bottom,
    ];
    let size = if resizes {
        SET_WINDOW_POS_FLAGS(0)
    } else {
        SWP_NOSIZE
    };
    window.set_position(None, bounds, flags | size);
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if !PINNING.load(Ordering::Relaxed)
        || window.is_invalid()
        || object != OBJID_WINDOW.0
        || child != CHILDID_SELF as i32
    {
        return;
    }
    let window = Window::from(window);
    let Some(role) = get_role(window) else {
        return;
    };
    match event {
        EVENT_SYSTEM_MOVESIZESTART => {
            PINS.lock().moving.insert(window);
            // The move loop ends when the window loses the mouse capture,
            // which its default handling of WM_CANCELMODE does
            window.post(WM_CANCELMODE, 0);
            info!(
                "Desk: a move or resize of {} is cancelled (a phone's workspace)",
                window.describe()
            );
        }
        EVENT_SYSTEM_MOVESIZEEND => {
            PINS.lock().moving.remove(&window);
            if let Role::Front(place) = role {
                keep_front(window, &place);
            }
        }
        EVENT_SYSTEM_MINIMIZESTART => {
            if let Role::Front(_) = role {
                window.show_async(SW_RESTORE);
                info!(
                    "Desk: {} stays up (in front on the phone)",
                    window.describe()
                );
            }
        }
        // Back from minimized: its place may have changed meanwhile (alone now,
        // or another column), and the moves of the restore came while it
        // was still minimized
        EVENT_SYSTEM_MINIMIZEEND | EVENT_OBJECT_LOCATIONCHANGE => {
            if let Role::Front(place) = role
                && (event == EVENT_SYSTEM_MINIMIZEEND || !PINS.lock().moving.contains(&window))
            {
                keep_front(window, &place);
            }
        }
        _ => {}
    }
}

/// Looks at every front window again now and then: what an event alone didn't settle (a
/// correction undone while the next was held back as a duplicate) is put right within half a
/// second
fn recheck() {
    if !PINNING.load(Ordering::Relaxed) {
        return;
    }
    let fronts: Vec<Window> = {
        let pins = PINS.lock();
        let fronts = pins.workspaces.values().flat_map(|w| &w.front);
        fronts
            .copied()
            .filter(|window| !pins.moving.contains(window))
            .collect()
    };
    for window in fronts {
        let Some(Role::Front(place)) = get_role(window) else {
            continue;
        };
        // A window in front is never minimized: the phone shows it
        if window.exists() && window.is_minimized() {
            if is_new_correction(window, Correction::Restore) {
                window.show_async(SW_SHOWNOACTIVATE);
            }
            continue;
        }
        keep_front(window, &place);
    }
}

fn start_guard() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        thread::spawn(|| {
            let _desktop = enter_input_desktop();
            let hook = |first, last| {
                let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
                let hook =
                    unsafe { SetWinEventHook(first, last, None, Some(on_event), 0, 0, flags) };
                !hook.is_invalid()
            };
            let hooked = hook(EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MINIMIZEEND)
                & hook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE);
            info!(
                "Desk: workspace guard {} ({})",
                if hooked { "watching" } else { "failed to hook" },
                unsafe { GetLastError() }.0
            );
            unsafe { SetTimer(None, 0, 500, None) };
            let mut message = MSG::default();
            while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                if message.message == WM_TIMER && message.hwnd.is_invalid() {
                    recheck();
                    continue;
                }
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        });
    });
}

pub fn unpin(client: &str) {
    let mut pins = PINS.lock();
    pins.workspaces.remove(client);
    PINNING.store(!pins.workspaces.is_empty(), Ordering::Relaxed);
}

/// Lets go of a window another client took
pub fn forget(window: Window) {
    for workspaces in PINS.lock().workspaces.values_mut() {
        workspaces.front.retain(|front| *front != window);
        workspaces.back.remove(&window);
    }
}

pub fn pin(client: &str, desk: RECT, work: RECT, front: &[Window], back: &[Window]) {
    {
        let mut pins = PINS.lock();
        if front.is_empty() && back.is_empty() {
            pins.workspaces.remove(client);
        } else {
            let workspaces = Workspaces {
                front: front.to_vec(),
                back: back.iter().copied().collect(),
                desk,
                work,
            };
            pins.workspaces.insert(client.into(), workspaces);
        }
        pins.corrections.clear();
        pins.asked.clear();
        pins.pending.clear();
        PINNING.store(!pins.workspaces.is_empty(), Ordering::Relaxed);
    }
    start_guard();
    let mut names = Vec::new();
    for &window in front {
        names.push(window.describe());
        // The phone activates the focused one; the move that follows a
        // restore puts each in its place
        if window.is_minimized() {
            window.show_async(SW_SHOWNOACTIVATE);
        }
        if let Some(Role::Front(place)) = get_role(window) {
            keep_front(window, &place);
        }
    }
    info!(
        "Desk: workspaces pinned, front {}, {} behind",
        if names.is_empty() {
            "none".into()
        } else {
            names.join(" | ")
        },
        back.len()
    );
}
