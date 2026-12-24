//! Which visible window shows a game on the captured display

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, warn};
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::Shell::{
    QUNS_NOT_PRESENT, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GWL_EXSTYLE,
    GWL_STYLE, GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetLayeredWindowAttributes,
    GetMessageW, GetShellWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HSHELL_WINDOWACTIVATED, HSHELL_WINDOWDESTROYED, IsIconic,
    IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, LWA_COLORKEY, MSG, MSGFLT_ALLOW,
    RegisterClassExW, RegisterShellHookWindow, RegisterWindowMessageW, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_CAPTION, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_THICKFRAME,
};
use windows::core::w;

use crate::lossless::{enum_windows, get_short_image_path, get_window_rect};
use crate::process;

const SMALL_OVERLAY_COVERAGE: f64 = 15.0;

/// The first window over the game, or over where one would be
#[derive(Default, Clone)]
pub struct Blocker {
    pub pid: u32,
    pub exe: String,
    pub class: String,
    pub title: String,
    pub rect: RECT,
    pub coverage: f64,
    pub reason: &'static str,
    pub classification: &'static str,
    pub opaque: bool,
    pub framed: bool,
    pub passive_overlay: bool,
    pub desktop_ui: bool,
}

#[derive(Default, Clone)]
pub struct Foreground {
    pub valid_window: bool,
    pub fullscreen: bool,
    pub has_active_app: bool,
    pub matches_active_app: bool,
    pub tracks_app_window: bool,
    pub pid: u32,
    pub exe: String,
    pub app_name: String,
    pub app_exe: String,
    pub source: &'static str,
    pub matching_window_seen: bool,
    pub matching_game_fullscreen: bool,
    pub ignored_passive_windows: u32,
    pub blocker: Option<Blocker>,
    pub definite_desktop_blocker: Option<u32>,
}

impl Foreground {
    pub fn is_desktop_or_unknown(&self) -> bool {
        matches!(self.source, "desktop-visible" | "visibility-unknown")
    }
}

fn get_style(window: HWND) -> WINDOW_STYLE {
    WINDOW_STYLE(unsafe { GetWindowLongPtrW(window, GWL_STYLE) } as u32)
}

fn get_ex_style(window: HWND) -> WINDOW_EX_STYLE {
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32)
}

fn is_framed(window: HWND) -> bool {
    (get_style(window) & (WS_CAPTION | WS_THICKFRAME)).0 != 0
}

fn get_layered_attributes(window: HWND) -> Option<(LAYERED_WINDOW_ATTRIBUTES_FLAGS, u8)> {
    let mut alpha = 255;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
    unsafe { GetLayeredWindowAttributes(window, None, Some(&mut alpha), Some(&mut flags)) }
        .ok()
        .map(|()| (flags, alpha))
}

fn get_class(window: HWND) -> String {
    let mut class = [0; 256];
    let length = unsafe { GetClassNameW(window, &mut class) };
    String::from_utf16_lossy(&class[..length.max(0) as usize])
}

fn get_title(window: HWND) -> String {
    let length = unsafe { GetWindowTextLengthW(window) };
    let mut title = vec![0; length.max(0) as usize + 1];
    let copied = unsafe { GetWindowTextW(window, &mut title) };
    String::from_utf16_lossy(&title[..copied.max(0) as usize])
}

fn is_shell_window(window: HWND, class: &str) -> bool {
    window == unsafe { GetDesktopWindow() }
        || window == unsafe { GetShellWindow() }
        || matches!(
            class,
            "Progman" | "WorkerW" | "SHELLDLL_DefView" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
}

fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) }.is_ok()
        && cloaked != 0
}

fn has_visible_alpha(window: HWND) -> bool {
    !get_ex_style(window).contains(WS_EX_LAYERED)
        || get_layered_attributes(window)
            .is_none_or(|(flags, alpha)| !flags.contains(LWA_ALPHA) || alpha != 0)
}

fn is_opaque(window: HWND) -> bool {
    !get_ex_style(window).contains(WS_EX_LAYERED)
        || get_layered_attributes(window).is_some_and(|(flags, alpha)| {
            !flags.contains(LWA_COLORKEY) && flags.contains(LWA_ALPHA) && alpha == 255
        })
}

fn has_overlay_style(window: HWND) -> bool {
    let style = get_ex_style(window);
    (style & (WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)).0 != 0
        || style.contains(WS_EX_LAYERED | WS_EX_TOOLWINDOW)
}

fn is_passive_host(window: HWND) -> bool {
    (!is_framed(window) && has_overlay_style(window))
        || (get_ex_style(window).contains(WS_EX_LAYERED)
            && get_layered_attributes(window).is_some_and(|(flags, alpha)| {
                flags.contains(LWA_COLORKEY) || (flags.contains(LWA_ALPHA) && alpha < 255)
            }))
}

fn intersect(a: &RECT, b: &RECT) -> Option<RECT> {
    let out = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (out.right > out.left && out.bottom > out.top).then_some(out)
}

fn get_coverage(rect: &RECT, display: &RECT) -> f64 {
    let area = |rect: &RECT| {
        (i64::from(rect.right) - i64::from(rect.left))
            * (i64::from(rect.bottom) - i64::from(rect.top))
    };
    let total = area(display);
    match intersect(rect, display) {
        Some(shared) if total > 0 => (area(&shared) as f64 * 100.0 / total as f64).min(100.0),
        _ => 0.0,
    }
}

/// Allows only a tiny DWM rounding or border tolerance: a looser one takes a window that leaves
/// a strip of the desktop visible for a fullscreen game
fn covers(rect: &RECT, display: &RECT) -> bool {
    rect.left <= display.left + 2
        && rect.top <= display.top + 2
        && rect.right >= display.right - 2
        && rect.bottom >= display.bottom - 2
}

fn get_frame_rect(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .is_ok()
    .then_some(rect)
    .or_else(|| get_window_rect(window))
}

fn get_visible_rect(window: HWND, display: &RECT) -> Option<RECT> {
    if !unsafe { IsWindowVisible(window) }.as_bool()
        || unsafe { IsIconic(window) }.as_bool()
        || is_cloaked(window)
        || !has_visible_alpha(window)
    {
        return None;
    }
    let rect = get_frame_rect(window)?;
    let shared = intersect(&rect, display)?;
    // Ignore DWM and input-sink slivers and the hidden edge of an auto-hidden taskbar.
    // Actual taskbars, menus, notifications and application windows are much larger.
    (shared.right - shared.left >= 3 && shared.bottom - shared.top >= 3).then_some(rect)
}

fn get_base_name(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_desktop_process(exe: &str) -> bool {
    matches!(
        get_base_name(exe).as_str(),
        "explorer.exe"
            | "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "shellexperiencehost.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "systemsettings.exe"
            | "applicationframehost.exe"
    )
}

/// Shell furniture that floats above a fullscreen game during an alt-tab isn't evidence that the
/// game stopped being fullscreen. If the desktop really is exposed, the window underneath still
/// blocks.
fn is_transient_overlay(class: &str, covers_display: bool) -> bool {
    match class {
        "XamlExplorerHostIslandWindow"
        | "MultitaskingViewFrame"
        | "TaskSwitcherWnd"
        | "TaskSwitcherOverlayWnd"
        | "ForegroundStaging" => true,
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => !covers_display,
        _ => false,
    }
}

#[derive(Clone)]
struct Window {
    pid: u32,
    exe: String,
    class: String,
    title: String,
    rect: RECT,
    coverage: f64,
    belongs_to_app: bool,
    desktop_ui: bool,
    passive: bool,
    opaque: bool,
    framed: bool,
}

impl Window {
    fn into_blocker(self, is_overlay: bool, needs_match: bool) -> Blocker {
        let passive_overlay = is_overlay || self.passive || !self.opaque;
        Blocker {
            classification: if self.framed && !passive_overlay {
                "framed-application"
            } else if self.desktop_ui && !passive_overlay && self.coverage > SMALL_OVERLAY_COVERAGE
            {
                "desktop-ui"
            } else if passive_overlay {
                "passive-overlay"
            } else if self.coverage <= SMALL_OVERLAY_COVERAGE {
                "small-popup"
            } else {
                "borderless-overlay"
            },
            reason: if self.desktop_ui {
                "desktop-ui"
            } else if is_overlay {
                "passive-overlay"
            } else if needs_match && !self.belongs_to_app {
                "unrelated-window"
            } else {
                "not-fullscreen"
            },
            pid: self.pid,
            exe: self.exe,
            class: self.class,
            title: self.title,
            rect: self.rect,
            coverage: self.coverage,
            opaque: self.opaque,
            framed: self.framed,
            passive_overlay,
            desktop_ui: self.desktop_ui,
        }
    }
}

#[derive(Default)]
struct Stack {
    game: Option<Window>,
    blocker: Option<Window>,
    overlay: Option<Window>,
    definite_desktop_blocker: Option<u32>,
    matching_window_seen: bool,
    ignored_passive_windows: u32,
}

/// Reads the visible windows from the top until a fullscreen game. Without a known app, the
/// first opaque window decides.
fn scan_windows(display: &RECT, matches_app: Option<&dyn Fn(u32, &str) -> bool>) -> Stack {
    let mut stack = Stack::default();
    enum_windows(|handle| {
        let Some(rect) = get_visible_rect(handle, display) else {
            return true;
        };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
        let exe = get_short_image_path(pid).unwrap_or_default();
        let class = get_class(handle);
        let framed = is_framed(handle);
        let belongs_to_app = matches_app.is_some_and(|matches| matches(pid, &exe));
        let desktop_ui = is_shell_window(handle, &class)
            || is_desktop_process(&exe)
            || (matches_app.is_none() && exe.is_empty());
        let fullscreen = !framed && covers(&rect, display);
        let window = Window {
            pid,
            title: get_title(handle),
            rect,
            coverage: get_coverage(&rect, display),
            belongs_to_app,
            desktop_ui,
            // DirectComposition, Electron and CEF overlays commonly keep transparent
            // top-level hosts above the game. Win32 reports these hosts as visible
            // even when they paint no pixels.
            passive: if desktop_ui {
                is_transient_overlay(&class, fullscreen)
            } else {
                !belongs_to_app && is_passive_host(handle)
            },
            opaque: is_opaque(handle),
            framed,
            exe,
            class,
        };
        stack.matching_window_seen |= belongs_to_app;

        let is_game = matches_app.is_none() || belongs_to_app;
        if window.passive || (!desktop_ui && !window.opaque) {
            stack.ignored_passive_windows += 1;
            if !belongs_to_app && stack.overlay.is_none() {
                stack.overlay = Some(window);
            }
            true
        } else if !desktop_ui && is_game && fullscreen {
            stack.game = Some(window);
            false
        } else if !desktop_ui && belongs_to_app {
            true
        } else {
            if stack.definite_desktop_blocker.is_none()
                && (framed || (desktop_ui && window.coverage > SMALL_OVERLAY_COVERAGE))
            {
                stack.definite_desktop_blocker = Some(pid);
            }
            stack.blocker.get_or_insert(window);
            matches_app.is_some()
        }
    });
    stack
}

fn is_fullscreen_foreground(window: HWND, display: &RECT) -> bool {
    !is_framed(window)
        && get_window_rect(window).is_some_and(|rect| get_coverage(&rect, display) >= 90.0)
}

/// The game hint is the last confirmed game, for when the app's processes aren't known
pub fn take_snapshot(display: Option<&RECT>, hint_pid: u32, hint_exe: &str) -> Foreground {
    let mut state = Foreground::default();
    let window = unsafe { GetForegroundWindow() };
    if !window.is_invalid()
        && !is_shell_window(window, &get_class(window))
        && unsafe { IsWindowVisible(window) }.as_bool()
        && !unsafe { IsIconic(window) }.as_bool()
        && !is_cloaked(window)
        && has_visible_alpha(window)
    {
        state.valid_window = true;
        state.fullscreen = display.is_some_and(|display| is_fullscreen_foreground(window, display));
        unsafe { GetWindowThreadProcessId(window, Some(&mut state.pid)) };
        state.exe = get_short_image_path(state.pid).unwrap_or_default();
    }
    let app = process::get_running_app();
    let is_trackable = app.as_ref().is_some_and(|(_, is_trackable)| *is_trackable);
    if let Some((name, _)) = app {
        state.has_active_app = true;
        state.app_name = name;
    }

    let Some(display) = display else {
        if !state.has_active_app {
            state.app_exe = state.exe.clone();
            state.source = "none";
        } else if process::is_app_process(state.pid) {
            state.matches_active_app = true;
            state.app_exe = state.exe.clone();
            state.source = "process";
        } else {
            state.source = "foreground-mismatch";
        }
        return state;
    };

    let hint = get_base_name(hint_exe);
    let matches_hint = |pid: u32, exe: &str| {
        (hint_pid != 0 && pid == hint_pid) || (!hint.is_empty() && get_base_name(exe) == hint)
    };
    let matches_process = |pid: u32, _: &str| process::is_app_process(pid);
    let matches_app: Option<&dyn Fn(u32, &str) -> bool> = if is_trackable {
        Some(&matches_process)
    } else if hint_pid != 0 || !hint_exe.is_empty() {
        Some(&matches_hint)
    } else {
        None
    };
    state.tracks_app_window = matches_app.is_some();
    let stack = scan_windows(display, matches_app);
    let blocked = stack.blocker.is_some();
    state.ignored_passive_windows = stack.ignored_passive_windows;
    state.matching_window_seen = stack.matching_window_seen;
    state.matching_game_fullscreen = stack.game.is_some();
    state.definite_desktop_blocker = stack.definite_desktop_blocker;
    state.blocker = stack
        .blocker
        .map(|window| window.into_blocker(false, matches_app.is_some()))
        .or_else(|| {
            stack
                .overlay
                .map(|window| window.into_blocker(true, matches_app.is_some()))
        });
    if let Some(game) = stack.game {
        state.valid_window = true;
        state.fullscreen = true;
        state.matches_active_app = true;
        state.pid = game.pid;
        state.app_exe = game.exe.clone();
        state.exe = game.exe;
        state.source = if is_trackable {
            "process-visible"
        } else {
            "fullscreen-visible"
        };
    } else {
        state.source = if blocked {
            "desktop-visible"
        } else {
            "visibility-unknown"
        };
    }
    state
}

#[derive(Clone, Copy, PartialEq)]
pub enum Verdict {
    Unknown,
    Desktop,
    Fullscreen,
}

impl Verdict {
    pub fn get_name(self) -> &'static str {
        match self {
            Verdict::Unknown => "unknown",
            Verdict::Desktop => "desktop",
            Verdict::Fullscreen => "fullscreen",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Detection {
    pub verdict: Verdict,
    pub provider: &'static str,
    pub pid: u32,
}

/// The window the shell last reported as a fullscreen app
struct RudeWindow {
    handle: isize,
    pid: u32,
    deadline: Instant,
}

static RUDE_WINDOW: Mutex<Option<RudeWindow>> = Mutex::new(None);
static SHELL_MESSAGE: AtomicU32 = AtomicU32::new(0);
static SHELL_HOOK_READY: AtomicBool = AtomicBool::new(false);

fn lock_rude_window() -> MutexGuard<'static, Option<RudeWindow>> {
    RUDE_WINDOW.lock().unwrap_or_else(PoisonError::into_inner)
}

fn get_window_pid(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

unsafe extern "system" fn handle_shell_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    const HSHELL_RUDEAPPACTIVATED: u32 = 0x8004;
    const CACHE_LIFETIME: Duration = Duration::from_secs(5);

    if message == WM_WTSSESSION_CHANGE {
        *lock_rude_window() = None;
        return LRESULT(0);
    }
    if message != SHELL_MESSAGE.load(Relaxed) || message == 0 {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let window = HWND(lparam.0 as *mut c_void);
    let mut rude = lock_rude_window();
    match wparam.0 as u32 {
        HSHELL_RUDEAPPACTIVATED => {
            let pid = get_window_pid(window);
            *rude = (pid != 0).then(|| RudeWindow {
                handle: lparam.0,
                pid,
                deadline: Instant::now() + CACHE_LIFETIME,
            });
        }
        HSHELL_WINDOWACTIVATED => match rude.as_mut() {
            Some(rude) if rude.handle == lparam.0 => {
                rude.deadline = Instant::now() + CACHE_LIFETIME
            }
            // Non-activating and transparent tool windows are common overlay hosts.
            // Let them bridge a brief activation, but never indefinitely.
            _ if window.is_invalid() || !has_overlay_style(window) => *rude = None,
            _ => {}
        },
        HSHELL_WINDOWDESTROYED if rude.as_ref().is_some_and(|rude| rude.handle == lparam.0) => {
            *rude = None;
        }
        _ => {}
    }
    LRESULT(0)
}

/// The window and its hook live as long as this thread, which pumps their messages until the
/// process exits
fn run_shell_hook() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let class_name = w!("SunshineFullscreenDetectorWindow");
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(handle_shell_message),
        hInstance: instance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        warn!(
            "Fullscreen detector: failed to register Shell hook window class [{}]",
            unsafe { GetLastError() }.0
        );
        return;
    }
    let shell_message = unsafe { RegisterWindowMessageW(w!("SHELLHOOK")) };
    SHELL_MESSAGE.store(shell_message, Relaxed);
    let window = match unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class_name,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    } {
        Ok(window) => window,
        Err(e) => {
            warn!(
                "Fullscreen detector: failed to create Shell hook window [{}]",
                e.code().0 & 0xFFFF
            );
            return;
        }
    };
    if shell_message != 0
        && let Err(e) =
            unsafe { ChangeWindowMessageFilterEx(window, shell_message, MSGFLT_ALLOW, None) }
    {
        warn!(
            "Fullscreen detector: failed to allow Shell hook message [{}]",
            e.code().0 & 0xFFFF
        );
    }
    if let Err(e) = unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) } {
        warn!(
            "Fullscreen detector: failed to register session notifications [{}]",
            e.code().0 & 0xFFFF
        );
    }
    if shell_message == 0 || !unsafe { RegisterShellHookWindow(window) }.as_bool() {
        warn!(
            "Fullscreen detector: Shell hook unavailable [{}]; continuing with remaining providers",
            unsafe { GetLastError() }.0
        );
    } else {
        SHELL_HOOK_READY.store(true, Relaxed);
        debug!("Fullscreen detector: Shell hook provider ready");
    }
    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    SHELL_HOOK_READY.store(false, Relaxed);
}

/// The fullscreen app the shell reported, if it still covers the display
fn sample_shell_hook(display: &RECT) -> Option<u32> {
    static START: Once = Once::new();
    START.call_once(|| {
        thread::spawn(run_shell_hook);
    });
    if !SHELL_HOOK_READY.load(Relaxed) {
        return None;
    }
    let (window, pid) = {
        let mut rude = lock_rude_window();
        let current = rude.as_ref().map(|rude| {
            let window = HWND(rude.handle as *mut c_void);
            let is_current = Instant::now() < rude.deadline && get_window_pid(window) == rude.pid;
            (window, rude.pid, is_current)
        });
        match current {
            Some((window, pid, true)) => (window, pid),
            _ => {
                *rude = None;
                return None;
            }
        }
    };
    let covers_display = unsafe { IsWindowVisible(window) }.as_bool()
        && !unsafe { IsIconic(window) }.as_bool()
        && !is_cloaked(window)
        && get_frame_rect(window).is_some_and(|rect| covers(&rect, display));
    // The handle can be destroyed and reused after the check above
    (covers_display && get_window_pid(window) == pid).then_some(pid)
}

/// Asks four fullscreen providers in order: a full-monitor window of the launched game, the
/// shell's fullscreen activation feed, its session-wide exclusive D3D state, and generic
/// borderless geometry. The desktop is reported only once all of them decline.
pub fn detect_fullscreen(foreground: &Foreground, display: &RECT) -> Detection {
    let detect = |verdict, provider, pid| Detection {
        verdict,
        provider,
        pid,
    };
    // Only the exact exclusive D3D answer is conclusive: the other states are
    // ambiguous (presentation mode, quiet time, Store app, or merely accepting
    // notifications)
    let notification = unsafe { SHQueryUserNotificationState() }.ok();
    // A missing interactive session precludes a visible game
    if notification == Some(QUNS_NOT_PRESENT) {
        return detect(Verdict::Desktop, "notification-state", 0);
    }
    let shell = sample_shell_hook(display);
    let blocker = foreground.blocker.as_ref();

    let is_tracked_fullscreen = (foreground.source == "process-visible"
        || (foreground.source == "fullscreen-visible" && foreground.tracks_app_window))
        && foreground.matches_active_app
        && foreground.fullscreen;
    let is_definitely_blocked = is_tracked_fullscreen
        && blocker.is_some_and(|blocker| {
            foreground.definite_desktop_blocker.is_some()
                || (!blocker.passive_overlay
                    && (blocker.framed
                        || (blocker.desktop_ui && blocker.coverage > SMALL_OVERLAY_COVERAGE)))
        });
    if is_tracked_fullscreen && !is_definitely_blocked {
        let provider = if blocker.is_some() {
            "overlay-preserved"
        } else {
            "tracked-window"
        };
        return detect(Verdict::Fullscreen, provider, foreground.pid);
    }
    // Another PID can be the game that a tracked launcher just handed off to
    if let Some(pid) = shell {
        return detect(Verdict::Fullscreen, "shell-hook", pid);
    }
    if notification == Some(QUNS_RUNNING_D3D_FULL_SCREEN) {
        return detect(Verdict::Fullscreen, "notification-state", 0);
    }
    if foreground.source == "fullscreen-visible" && foreground.valid_window && foreground.fullscreen
    {
        return detect(Verdict::Fullscreen, "borderless-window", foreground.pid);
    }
    let is_desktop_visible = foreground.source == "desktop-visible";
    if let Some(blocker) = blocker
        && is_desktop_visible
        && blocker.opaque
        && !blocker.framed
        && !blocker.passive_overlay
        && !blocker.desktop_ui
        && covers(&blocker.rect, display)
    {
        return detect(Verdict::Fullscreen, "borderless-window", blocker.pid);
    }

    let blocker_pid = blocker.map_or(0, |blocker| blocker.pid);
    if is_definitely_blocked {
        let pid = foreground.definite_desktop_blocker.unwrap_or(blocker_pid);
        return detect(Verdict::Desktop, "desktop-window", pid);
    }
    if (is_desktop_visible
        && blocker.is_some_and(|blocker| blocker.reason == "desktop-ui" || blocker.opaque))
        || (foreground.tracks_app_window && !foreground.matching_game_fullscreen)
    {
        return detect(Verdict::Desktop, "desktop-window", blocker_pid);
    }
    detect(Verdict::Unknown, "none", 0)
}
