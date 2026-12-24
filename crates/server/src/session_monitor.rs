//! Shuts us down when the user logs off, Windows shuts down or our console is closed

use std::ffi::c_int;
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use log::{error, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Console::{CTRL_CLOSE_EVENT, SetConsoleCtrlHandler};
use windows::Win32::System::Threading::{GetCurrentThreadId, SetProcessShutdownParameters};
use windows::Win32::System::WindowsProgramming::SHUTDOWN_NORETRY;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ENDSESSION, WM_QUIT, WNDCLASSW,
};
use windows::core::{BOOL, w};

/// Requests the shutdown and returns
type Exit = extern "C" fn(code: c_int);

static EXIT: OnceLock<Exit> = OnceLock::new();
/// With the thread's ID
static MONITOR: Mutex<Option<(u32, JoinHandle<()>)>> = Mutex::new(None);

unsafe extern "system" fn handle_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message != WM_ENDSESSION {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    if wparam.0 != 0 {
        info!("Received WM_ENDSESSION");
        EXIT.get().unwrap()(0);
    }
    LRESULT(0)
}

unsafe extern "system" fn handle_console_event(event: u32) -> BOOL {
    if event == CTRL_CLOSE_EVENT {
        info!("Console closed handler called");
        EXIT.get().unwrap()(0);
        // Windows ends the process once this returns
        loop {
            thread::park();
        }
    }
    false.into()
}

fn run() {
    let class = WNDCLASSW {
        lpfnWndProc: Some(handle_message),
        lpszClassName: w!("SunshineSessionMonitorClass"),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        error!("Failed to register session monitor window class");
        return;
    }
    let window = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            w!("Sunshine Session Monitor Window"),
            WINDOW_STYLE(0),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            None,
            None,
        )
    } {
        Ok(window) => window,
        Err(e) => {
            error!("Failed to create session monitor window: {e}");
            return;
        }
    };
    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&message) };
    }
    let _ = unsafe { DestroyWindow(window) };
}

#[unsafe(no_mangle)]
extern "C" fn rust_session_monitor_start(exit: Exit) {
    let _ = EXIT.set(exit);
    // Wait as long as possible to terminate Sunshine.exe during logoff/shutdown
    if let Err(e) = unsafe { SetProcessShutdownParameters(0x100, SHUTDOWN_NORETRY) } {
        warn!("Couldn't set the shutdown parameters: {e}");
    }
    // Processes that load gdi32.dll only receive shutdown notifications through a window
    let (sender, id) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name("session_monitor".into())
        .spawn(move || {
            // Creates the message queue, which the stop posts to
            let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
            let _ = sender.send(unsafe { GetCurrentThreadId() });
            run();
        });
    match thread {
        Ok(thread) => *MONITOR.lock().unwrap() = id.recv().ok().map(|id| (id, thread)),
        Err(e) => error!("Couldn't start the session monitor: {e}"),
    }
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(handle_console_event), true) } {
        warn!("Couldn't watch for the console closing: {e}");
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_session_monitor_stop() {
    let Some((id, thread)) = MONITOR.lock().unwrap().take() else {
        return;
    };
    if let Err(e) = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) }
        && !thread.is_finished()
    {
        warn!("Failed to post WM_QUIT to session monitor thread: {e}");
    }
    let _ = thread.join();
}
