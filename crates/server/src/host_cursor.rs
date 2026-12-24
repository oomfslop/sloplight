//! The host's mouse cursor, for clients that draw it themselves

/// Without a size when only its position is known
#[derive(Clone, Default)]
pub struct Cursor {
    pub is_visible: bool,
    /// In its display, and the size of that
    pub position: [i32; 4],
    /// 0 without an image
    pub image_id: u64,
    /// The IDC_* it is, or 0
    pub system_cursor: i32,
    pub hotspot: [i32; 2],
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

#[cfg(windows)]
pub use windows::Watcher;

/// Not implemented here
#[cfg(not(windows))]
pub struct Watcher;

#[cfg(not(windows))]
impl Watcher {
    pub fn start(_: impl FnMut(Cursor) + Send + 'static) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::Cell;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::os::windows::io::OwnedHandle;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use log::{debug, warn};
    use windows::Win32::Foundation::{GetLastError, HWND, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetDIBits,
        GetMonitorInfoW, GetObjectW, HBITMAP, HDC, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint, ReleaseDC,
    };
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, DispatchMessageW, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_SHOW, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO, LoadCursorW, MSG,
        MsgWaitForMultipleObjects, OBJID_CURSOR, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
        WINEVENT_OUTOFCONTEXT,
    };
    use windows::core::{Owned, PCWSTR};

    use super::Cursor;
    use crate::win::{self, borrow, own};
    use crate::win_capture::sync_thread_desktop;

    const DESKTOP_POLL: Duration = Duration::from_millis(250);

    pub struct Watcher {
        stop: OwnedHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl Watcher {
        pub fn start(on_change: impl FnMut(Cursor) + Send + 'static) -> Option<Self> {
            let stop = own(unsafe { CreateEventW(None, true, false, None) }.ok()?);
            let stopped = stop.try_clone().ok()?;
            let thread = thread::Builder::new()
                .name("host-cursor".into())
                .spawn(move || run(&stopped, on_change))
                .ok()?;
            Some(Self {
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            let _ = unsafe { SetEvent(borrow(&self.stop)) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    thread_local! {
        static HAS_CHANGED: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "system" fn handle_event(
        _: HWINEVENTHOOK,
        _: u32,
        _: HWND,
        object: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
        if object == OBJID_CURSOR.0 {
            HAS_CHANGED.set(true);
        }
    }

    fn run(stop: &OwnedHandle, mut on_change: impl FnMut(Cursor)) {
        // DPI-unaware threads get cursors (and monitors) scaled down to 96 DPI
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let mut state = State::default();
        // WinEvent hooks only see the thread's desktop, and SetThreadDesktop fails while the
        // thread owns hooks: rebind on every input desktop switch (UAC, lock screen).
        loop {
            sync_thread_desktop();
            let desktop = win::get_thread_desktop_name();
            let hooks = [
                (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
                (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            ]
            .map(|(first, last)| unsafe {
                // They arrive on this thread while it pumps messages
                SetWinEventHook(
                    first,
                    last,
                    None,
                    Some(handle_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            });
            if hooks.iter().any(HWINEVENTHOOK::is_invalid) {
                warn!(
                    "Host cursor: SetWinEventHook failed: {}",
                    unsafe { GetLastError() }.0
                );
            }
            state.refresh(&mut on_change);
            let is_stopped = watch(stop, &desktop, || state.refresh(&mut on_change));
            for hook in hooks.into_iter().filter(|hook| !hook.is_invalid()) {
                let _ = unsafe { UnhookWinEvent(hook) };
            }
            if is_stopped {
                return;
            }
        }
    }

    /// Until another desktop gets the input, or it's stopped, which returns true
    fn watch(stop: &OwnedHandle, desktop: &Option<String>, mut refresh: impl FnMut()) -> bool {
        const HAS_MESSAGE: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);
        let mut next_check = Instant::now() + DESKTOP_POLL;
        loop {
            let waited = unsafe {
                MsgWaitForMultipleObjects(
                    Some(&[borrow(stop)]),
                    false,
                    DESKTOP_POLL.as_millis() as u32,
                    QS_ALLINPUT,
                )
            };
            match waited {
                HAS_MESSAGE => {
                    let mut message = MSG::default();
                    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                        unsafe { DispatchMessageW(&message) };
                    }
                    if HAS_CHANGED.take() {
                        refresh();
                    }
                }
                WAIT_TIMEOUT => {}
                _ => return true,
            }
            if Instant::now() >= next_check {
                next_check = Instant::now() + DESKTOP_POLL;
                if win::get_input_desktop_name() != *desktop {
                    return false;
                }
            }
        }
    }

    #[derive(Default)]
    struct State {
        cursor: Cursor,
        /// Of the image
        handle: HCURSOR,
        is_reported: bool,
    }

    impl State {
        fn refresh(&mut self, on_change: &mut impl FnMut(Cursor)) {
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetCursorInfo(&mut info) }.is_err() {
                return;
            }
            let is_visible = info.flags.0 & CURSOR_SHOWING.0 != 0 && !info.hCursor.is_invalid();
            let cursor = &mut self.cursor;
            if self.is_reported
                && is_visible == cursor.is_visible
                && (!is_visible || info.hCursor == self.handle)
            {
                return;
            }
            self.is_reported = true;

            cursor.is_visible = is_visible;
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let at = info.ptScreenPos;
            if unsafe {
                GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut monitor)
            }
            .as_bool()
            {
                let rect = monitor.rcMonitor;
                cursor.position = [
                    at.x - rect.left,
                    at.y - rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                ];
            }
            // Animated cursors, as the busy spinner, only show their first frame
            if is_visible && info.hCursor != self.handle {
                self.handle = info.hCursor;
                cursor.system_cursor = find_system_cursor(info.hCursor);
                if !read_image(info.hCursor, cursor) {
                    debug!("Host cursor: couldn't read the cursor image");
                    cursor.image_id = 0;
                    (cursor.width, cursor.height) = (0, 0);
                    cursor.bgra.clear();
                }
            }
            on_change(cursor.clone());
        }
    }

    fn find_system_cursor(handle: HCURSOR) -> i32 {
        [
            32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649,
            32650, 32651,
        ]
        .into_iter()
        .find(|&id| {
            unsafe { LoadCursorW(None, PCWSTR(id as usize as *const u16)) }
                .is_ok_and(|system| system == handle)
        })
        .unwrap_or(0)
    }

    struct ScreenContext(HDC);

    impl Drop for ScreenContext {
        fn drop(&mut self) {
            unsafe { ReleaseDC(None, self.0) };
        }
    }

    impl ScreenContext {
        fn read_bitmap(&self, bitmap: HBITMAP, width: i32, height: i32) -> Option<Vec<[u8; 4]>> {
            let mut pixels = vec![[0; 4]; width as usize * height as usize];
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let rows = unsafe {
                GetDIBits(
                    self.0,
                    bitmap,
                    0,
                    height as u32,
                    Some(pixels.as_mut_ptr().cast()),
                    &mut info,
                    DIB_RGB_COLORS,
                )
            };
            (rows == height).then_some(pixels)
        }
    }

    fn read_image(handle: HCURSOR, cursor: &mut Cursor) -> bool {
        read_bitmaps(handle).is_some_and(|(width, height, hotspot, mask, color)| {
            let pixels = compose_image(width, &mask, color);
            cursor.bgra = pixels.into_flattened();
            (cursor.width, cursor.height, cursor.hotspot) = (width, height, hotspot);
            let mut hasher = DefaultHasher::new();
            (&cursor.bgra, width, height, hotspot).hash(&mut hasher);
            cursor.image_id = hasher.finish().max(1);
            true
        })
    }

    type Pixels = Vec<[u8; 4]>;

    #[allow(clippy::type_complexity)]
    fn read_bitmaps(handle: HCURSOR) -> Option<(usize, usize, [i32; 2], Pixels, Option<Pixels>)> {
        let mut icon = ICONINFO::default();
        unsafe { GetIconInfo(HICON(handle.0), &mut icon) }.ok()?;
        let (mask, color) = unsafe { (Owned::new(icon.hbmMask), Owned::new(icon.hbmColor)) };
        let has_color = !color.is_invalid();
        let mut info = BITMAP::default();
        let size = size_of_val(&info) as i32;
        if unsafe { GetObjectW((*mask).into(), size, Some((&raw mut info).cast())) } == 0 {
            return None;
        }
        // Monochrome cursors have no color bitmap; their mask is the AND mask stacked on the XOR
        // mask
        let (width, mask_height) = (info.bmWidth, info.bmHeight);
        let height = if has_color {
            mask_height
        } else {
            mask_height / 2
        };
        if width <= 0 || height <= 0 {
            return None;
        }
        let screen = ScreenContext(unsafe { GetDC(None) });
        let mask_height = if has_color { height } else { height * 2 };
        let mask = screen.read_bitmap(*mask, width, mask_height)?;
        let color = if has_color {
            Some(screen.read_bitmap(*color, width, height)?)
        } else {
            None
        };
        let hotspot = [icon.xHotspot as i32, icon.yHotspot as i32];
        Some((width as usize, height as usize, hotspot, mask, color))
    }

    /// GDI expanded the mask bits to black (0) and white (1) pixels
    fn compose_image(width: usize, mask: &[[u8; 4]], color: Option<Pixels>) -> Pixels {
        if let Some(mut pixels) = color {
            if pixels.iter().all(|pixel| pixel[3] == 0) {
                for (pixel, mask) in pixels.iter_mut().zip(mask) {
                    pixel[3] = if mask[0] != 0 { 0 } else { 255 };
                }
            }
            return pixels;
        }
        // AND 1 + XOR 1 inverts the screen, which a color cursor can't do (the text I-beam): draw
        // those pixels black with a white outline
        let (and, xor) = mask.split_at(mask.len() / 2);
        let is_inverted = |index: usize| and[index][0] != 0 && xor[index][0] != 0;
        (0..and.len())
            .map(|index| match (and[index][0] != 0, xor[index][0] != 0) {
                (false, true) => [255; 4],
                (false, false) | (true, true) => [0, 0, 0, 255],
                (true, false) => {
                    let x = index % width;
                    let is_outline = (x > 0 && is_inverted(index - 1))
                        || (x + 1 < width && is_inverted(index + 1))
                        || (index >= width && is_inverted(index - width))
                        || (index + width < and.len() && is_inverted(index + width));
                    if is_outline { [255; 4] } else { [0; 4] }
                }
            })
            .collect()
    }
}
