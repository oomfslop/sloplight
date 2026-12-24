//! Resizes in step with the app's painting.
//!
//! A window counts as painted at a size once it has been redrawn at it: Win32 apps paint when
//! asked (RedrawWindow with RDW_UPDATENOW returns when they have), a window without a redirection
//! surface (WinUI, XAML, swap chains) renders on a thread of its own over the next compositions.
//! While a resize the client asked for is being painted, the next one waits and only the newest
//! is applied after: a live resize goes at the app's own pace, and every size the window passes
//! through gets drawn whole (the client shows a window's picture while it is painted at its size).

use std::collections::{BTreeMap, BTreeSet};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{RDW_ALLCHILDREN, RDW_UPDATENOW, RedrawWindow};
use windows::Win32::UI::WindowsAndMessaging::{WM_NULL, WS_EX_NOREDIRECTIONBITMAP};

use super::state::move_frame;
use super::window::{Window, get_height, get_width};

/// A frame size, and its place on the virtual screen where that changes too
#[derive(Clone, Copy)]
pub struct Resize {
    pub at: Option<(i32, i32)>,
    pub size: (i32, i32),
}

struct State {
    /// At the last look
    size: (i32, i32),
    /// The size it is known painted at
    painted: Option<(i32, i32)>,
    /// When its size last changed
    changed: Instant,
    /// The newest resize asked for meanwhile
    pending: Option<Resize>,
    /// A worker is on it
    busy: bool,
    /// A layout has said it is painted at its size
    shown: bool,
    /// Not answering: looked at again then
    retry_at: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            size: (0, 0),
            painted: None,
            changed: Instant::now(),
            pending: None,
            busy: false,
            shown: false,
            retry_at: None,
        }
    }
}

static PAINTS: Mutex<BTreeMap<Window, State>> = Mutex::new(BTreeMap::new());

fn get_size(window: Window) -> Option<(i32, i32)> {
    window
        .get_frame()
        .map(|frame| (get_width(&frame), get_height(&frame)))
}

fn start(window: Window, state: &mut State) {
    if !state.busy {
        state.busy = true;
        thread::spawn(move || {
            work(window);
        });
    }
}

/// None when the window is gone
fn work(window: Window) -> Option<()> {
    let result = paint_pending(window);
    if result.is_none() {
        PAINTS.lock().remove(&window);
    }
    result
}

fn paint_pending(window: Window) -> Option<()> {
    loop {
        let resize = PAINTS.lock().entry(window).or_default().pending.take();
        if !window.exists() {
            return None;
        }
        // A window that does not answer is not waited for (its stable comes from the timeout
        // in is_stable() instead)
        if window.is_hung() || window.send(WM_NULL, 0, 0, 200).is_none() {
            let mut paints = PAINTS.lock();
            let state = paints.entry(window).or_default();
            state.busy = false;
            state.retry_at = Some(Instant::now() + Duration::from_millis(500));
            // Tried again then
            state.pending = state.pending.or(resize);
            return Some(());
        }
        // Synchronous: returns once the window has taken its new size
        if let Some(Resize { at, size }) = resize {
            let at = at.or_else(|| window.get_frame().map(|frame| (frame.left, frame.top)));
            if let Some(at) = at {
                move_frame(window, at, Some(size), false);
            }
        }
        let painted = get_size(window)?;
        let _ = unsafe {
            RedrawWindow(
                Some(window.into()),
                None,
                None,
                RDW_UPDATENOW | RDW_ALLCHILDREN,
            )
        };
        let composed = window.get_ex_style().contains(WS_EX_NOREDIRECTIONBITMAP);
        for _ in 0..if composed { 3 } else { 1 } {
            let _ = unsafe { DwmFlush() };
        }
        {
            let mut paints = PAINTS.lock();
            let state = paints.entry(window).or_default();
            if get_size(window) == Some(painted) {
                state.painted = Some(painted);
                state.shown = false;
            }
            if state.pending.is_none() && state.painted == Some(painted) {
                state.busy = false;
                return Some(());
            }
        }
        // Another resize waits: this size goes out first, in a layout and
        // a composition (so the client gets each painted size)
        for _ in 0..50 {
            if PAINTS.lock().get(&window).is_some_and(|state| state.shown) {
                break;
            }
            sleep(Duration::from_millis(1));
        }
        let _ = unsafe { DwmFlush() };
    }
}

/// A resize the client asked for: now, or after the one being painted
pub fn resize(window: Window, resize: Resize) {
    let mut paints = PAINTS.lock();
    let state = paints.entry(window).or_default();
    state.pending = Some(resize);
    start(window, state);
}

/// Whether it is painted at its size (a window that does not answer counts as painted after a
/// while)
pub fn is_stable(window: Window, size: (i32, i32)) -> bool {
    let now = Instant::now();
    let mut paints = PAINTS.lock();
    let state = paints.entry(window).or_default();
    if state.size != size {
        state.size = size;
        state.changed = now;
    }
    if state.painted == Some(size) {
        state.shown = true;
        return true;
    }
    if state.retry_at.is_none_or(|at| now >= at) {
        // Resized by something else, or not answering before
        start(window, state);
    }
    now - state.changed > Duration::from_millis(400)
}

/// Forgets windows no longer on the desk
pub fn retain(present: &BTreeSet<Window>) {
    PAINTS
        .lock()
        .retain(|window, state| state.busy || present.contains(window));
}
