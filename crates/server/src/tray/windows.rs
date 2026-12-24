use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use log::{Level, debug, error, info, log, warn};
use windows::Win32::Foundation::{
    HANDLE, HLOCAL, HWND, LPARAM, LRESULT, LocalFree, POINT, WPARAM,
};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_KERNEL_OBJECT, SetEntriesInAclW,
    SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR,
    PSID, SECURITY_MAX_SID_SIZE, WinWorldSid,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS,
    GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, THREAD_SYNCHRONIZE};
use windows::Win32::UI::Shell::{
    ExtractIconExW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_LARGE_ICON,
    NIIF_NONE, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK,
    NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetShellWindow, GetSystemMetrics, HICON, HMENU, IMAGE_ICON, KillTimer, LR_LOADFROMFILE,
    LoadImageW, MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage,
    PostThreadMessageW, RegisterClassExW, RegisterWindowMessageW, SM_CXICON, SM_CYICON,
    SetForegroundWindow, SetTimer, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, UnregisterClassW, WM_CONTEXTMENU, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSEXW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::{Icon, NAME, Toast, Update, open_page, open_ui, quit, restart, wait_for_stop};

const CALLBACK_MESSAGE: u32 = WM_USER + 1;
const RETRY_TIMER: usize = 1;
const CLASS_NAME: PCWSTR = w!("TRAY");
const ACTIONS: [(PCWSTR, fn()); 3] = [
    (w!("Open Vibeshine"), open_ui),
    (w!("Restart"), restart),
    (w!("Quit"), quit),
];

static THREAD: AtomicU32 = AtomicU32::new(0);

/// Makes the message loop look at the updates
pub fn wake() {
    let thread = THREAD.load(Ordering::Acquire);
    if thread != 0 {
        let _ = unsafe { PostThreadMessageW(thread, WM_NULL, WPARAM(0), LPARAM(0)) };
    }
}

struct Images {
    regular: HICON,
    toast: HICON,
}

/// The state of the thread's window. Calls to the shell can dispatch messages meanwhile, so
/// nothing stays borrowed through them.
#[derive(Default)]
struct State {
    window: Cell<HWND>,
    menu: Cell<HMENU>,
    images: RefCell<Vec<(Icon, Images)>>,
    icon: Cell<Option<Icon>>,
    tooltip: RefCell<String>,
    toast: RefCell<Option<Toast>>,
    toasted: Cell<Option<Instant>>,
    taskbar_created: Cell<u32>,
    /// Whether the shell has our icon
    added: Cell<bool>,
    failures: Cell<u32>,
}

thread_local! {
    static STATE: State = State::default();
}

fn copy_text(target: &mut [u16], text: &str) {
    let end = target.len() - 1;
    let mut length = 0;
    for c in text.chars() {
        let mut units = [0; 2];
        let units = c.encode_utf16(&mut units);
        if length + units.len() > end {
            break;
        }
        target[length..length + units.len()].copy_from_slice(units);
        length += units.len();
    }
    target[length] = 0;
}

impl State {
    fn create_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window.get(),
            uID: 1,
            uFlags: NIF_MESSAGE,
            uCallbackMessage: CALLBACK_MESSAGE,
            ..Default::default()
        };
        if let Some(image) = self.icon.get().and_then(|icon| self.get_image(icon, false)) {
            data.hIcon = image;
            data.uFlags |= NIF_ICON;
        }
        let tooltip = self.tooltip.borrow();
        if !tooltip.is_empty() {
            copy_text(&mut data.szTip, &tooltip);
            data.uFlags |= NIF_TIP | NIF_SHOWTIP;
        }
        data
    }

    fn get_image(&self, icon: Icon, toast: bool) -> Option<HICON> {
        let images = self.images.borrow();
        let (_, images) = images.iter().find(|(name, _)| *name == icon)?;
        let image = if toast { images.toast } else { images.regular };
        (!image.is_invalid()).then_some(image)
    }

    fn notify(&self, message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
        unsafe { Shell_NotifyIconW(message, data) }.as_bool()
    }

    fn register(&self, level: Level) -> bool {
        let mut data = self.create_data();
        if !self.notify(NIM_ADD, &data) {
            // The shell may still be tracking a half-registered icon for this identity
            // (e.g. a previous instance that died mid-update). Clear it and try once more.
            self.notify(NIM_DELETE, &data);
            if !self.notify(NIM_ADD, &data) {
                log!(level, "Shell_NotifyIconW(NIM_ADD) failed: {}", windows::core::Error::from_thread());
                return false;
            }
        }
        data.Anonymous = NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        };
        if !self.notify(NIM_SETVERSION, &data) {
            warn!(
                "Shell_NotifyIconW(NIM_SETVERSION) failed: {}",
                windows::core::Error::from_thread()
            );
        }
        true
    }

    fn schedule_retry(&self) {
        self.failures.set(self.failures.get() + 1);
        self.added.set(false);
        unsafe { SetTimer(Some(self.window.get()), RETRY_TIMER, 5000, None) };
    }

    /// The shell can refuse the icon for long stretches (around logon, Explorer crashes,
    /// installer-driven restarts): a timer retries until it accepts, warning only now and then
    fn try_register(&self) {
        let failures = self.failures.get();
        let level = if failures % 60 == 0 {
            Level::Warn
        } else {
            Level::Debug
        };
        if !self.register(level) {
            return self.schedule_retry();
        }
        if failures > 0 {
            info!("Tray icon registered after {failures} failed attempts");
        }
        self.failures.set(0);
        self.added.set(true);
        let _ = unsafe { KillTimer(Some(self.window.get()), RETRY_TIMER) };
        // Taskbar hosts (DisplayFusion multi-monitor taskbars, Explorer restarts) announce a new
        // taskbar on every rebuild, so replaying an old toast each time reads as spam
        let fresh = self
            .toasted
            .get()
            .is_some_and(|time| time.elapsed() <= Duration::from_secs(180));
        self.apply(fresh);
    }

    /// Without an icon a later registration applies the state
    fn apply(&self, with_toast: bool) {
        if !self.added.get() {
            return;
        }
        let mut data = self.create_data();
        if with_toast && let Some(toast) = self.toast.borrow().as_ref() {
            copy_text(&mut data.szInfoTitle, toast.title);
            copy_text(&mut data.szInfo, &toast.text);
            data.dwInfoFlags = NIIF_NONE;
            let image = self
                .get_image(toast.icon, true)
                .or_else(|| Some(data.hIcon).filter(|icon| !icon.is_invalid()));
            if let Some(image) = image {
                data.hBalloonIcon = image;
                data.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
            }
            data.uFlags |= NIF_INFO;
        }
        if self.notify(NIM_MODIFY, &data) {
            return;
        }
        warn!(
            "Shell_NotifyIconW(NIM_MODIFY) failed: {}",
            windows::core::Error::from_thread()
        );
        // The shell no longer has our icon, e.g. Explorer restarted without announcing it
        if self.register(Level::Warn) {
            self.notify(NIM_MODIFY, &data);
        } else {
            self.schedule_retry();
        }
    }

    fn update(&self, update: Update) {
        self.icon.set(Some(update.icon));
        // The old toast goes first
        self.toast.replace(None);
        self.tooltip.replace(NAME.into());
        self.apply(false);
        self.tooltip.replace(update.tooltip);
        self.toast.replace(Some(update.toast));
        self.toasted.set(Some(Instant::now()));
        self.apply(true);
    }

    fn open_menu(&self) {
        let window = self.window.get();
        let mut point = POINT::default();
        let command = unsafe {
            let _ = GetCursorPos(&mut point);
            let _ = SetForegroundWindow(window);
            TrackPopupMenu(
                self.menu.get(),
                TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                window,
                None,
            )
        };
        if let Some((_, action)) = usize::try_from(command.0 - 1)
            .ok()
            .and_then(|index| ACTIONS.get(index))
        {
            action();
        }
        // The menu needs it to dismiss properly
        let _ = unsafe { PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0)) };
    }

    fn handle_message(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match message {
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            WM_TIMER if wparam.0 == RETRY_TIMER => {
                if self.added.get() {
                    let _ = unsafe { KillTimer(Some(self.window.get()), RETRY_TIMER) };
                } else {
                    self.try_register();
                }
            }
            CALLBACK_MESSAGE => match lparam.0 as u32 & 0xFFFF {
                WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU => self.open_menu(),
                NIN_BALLOONUSERCLICK => {
                    let page = self.toast.borrow().as_ref().and_then(|toast| toast.page);
                    if let Some(page) = page {
                        open_page(page);
                    }
                }
                _ => return false,
            },
            _ if message == self.taskbar_created.get() && message != 0 => {
                self.added.set(false);
                self.try_register();
            }
            _ => return false,
        }
        true
    }
}

unsafe extern "system" fn handle_window_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = STATE.try_with(|state| state.handle_message(message, wparam, lparam));
    if handled.unwrap_or(false) {
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Explorer waits for our thread to remove the icon if we end unexpectedly. It can't open the
/// thread of a SYSTEM process unless everyone may wait for it.
fn allow_waiting() -> windows::core::Result<()> {
    unsafe {
        let thread: HANDLE = GetCurrentThread();
        let mut acl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            thread,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut acl),
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = SECURITY_MAX_SID_SIZE;
        let sid = PSID(sid.as_mut_ptr().cast());
        let result = CreateWellKnownSid(WinWorldSid, None, Some(sid), &mut size).and_then(|()| {
            let access = EXPLICIT_ACCESS_W {
                grfAccessPermissions: THREAD_SYNCHRONIZE.0,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: NO_INHERITANCE,
                Trustee: TRUSTEE_W {
                    TrusteeForm: TRUSTEE_IS_SID,
                    ptstrName: PWSTR(sid.0.cast()),
                    ..Default::default()
                },
            };
            let mut new_acl: *mut ACL = std::ptr::null_mut();
            SetEntriesInAclW(Some(&[access]), Some(acl), &mut new_acl).ok()?;
            let set = SetSecurityInfo(
                thread,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(new_acl),
                None,
            );
            LocalFree(Some(HLOCAL(new_acl.cast())));
            set.ok()
        });
        LocalFree(Some(HLOCAL(descriptor.0)));
        result
    }
}

fn is_default_desktop() -> bool {
    let Ok(desktop) = (unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_ENUMERATE.0),
        )
    }) else {
        return false;
    };
    let mut name = [0u16; 256];
    let read = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    let _ = unsafe { CloseDesktop(desktop) };
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    read.is_ok() && String::from_utf16_lossy(&name[..length]).eq_ignore_ascii_case("Default")
}

/// False when it has to stop
fn wait_for_desktop(updates: &Receiver<Update>) -> bool {
    while unsafe { GetShellWindow() }.is_invalid() {
        if wait_for_stop(updates, Duration::from_secs(1)) {
            return false;
        }
    }
    for _ in 0..60 {
        if is_default_desktop() {
            debug!("Interactive desktop ready for tray initialization");
            return true;
        }
        if wait_for_stop(updates, Duration::from_secs(1)) {
            return false;
        }
    }
    warn!("Timed out waiting for interactive desktop; system tray may not appear");
    true
}

fn load_images(folder: &str) -> Vec<(Icon, Images)> {
    [
        (Icon::Idle, "sunshine"),
        (Icon::Locked, "sunshine-locked"),
        (Icon::Playing, "sunshine-playing"),
        (Icon::Pausing, "sunshine-pausing"),
    ]
    .into_iter()
    .map(|(icon, name)| {
        let path = HSTRING::from(format!("{folder}/{name}.ico"));
        let mut regular = HICON::default();
        unsafe { ExtractIconExW(&path, 0, None, Some(&mut regular), 1) };
        let toast = unsafe {
            LoadImageW(
                None,
                &path,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXICON) * 2,
                GetSystemMetrics(SM_CYICON) * 2,
                LR_LOADFROMFILE,
            )
        }
        .map(|image| HICON(image.0))
        .unwrap_or_default();
        (icon, Images { regular, toast })
    })
    .collect()
}

fn create_menu() -> windows::core::Result<HMENU> {
    unsafe {
        let menu = CreatePopupMenu()?;
        for (index, (label, _)) in ACTIONS.into_iter().enumerate() {
            AppendMenuW(menu, MF_STRING, index + 1, label)?;
            if index == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            }
        }
        Ok(menu)
    }
}

/// A hidden top-level window: the shell's callbacks aren't reliable with a message-only one
fn create_window(state: &State) -> windows::core::Result<()> {
    unsafe {
        state
            .taskbar_created
            .set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(handle_window_message),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let window = CreateWindowExW(
            Default::default(),
            CLASS_NAME,
            None,
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .inspect_err(|_| {
            let _ = UnregisterClassW(CLASS_NAME, Some(instance));
        })?;
        state.window.set(window);
        // Explorer announces the taskbar at medium integrity, which an elevated window
        // doesn't get by default
        if let Err(e) = ChangeWindowMessageFilterEx(
            window,
            state.taskbar_created.get(),
            MSGFLT_ALLOW,
            None,
        ) {
            warn!("ChangeWindowMessageFilterEx(TaskbarCreated) failed: {e}");
        }
        Ok(())
    }
}

fn run_loop(state: &State, updates: &Receiver<Update>) {
    loop {
        loop {
            match updates.try_recv() {
                Ok(update) => state.update(update),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let mut message = MSG::default();
        // Zero once the window is destroyed
        if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 <= 0 {
            return;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn destroy(state: &State) {
    let window = state.window.take();
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        for (_, images) in state.images.take() {
            for image in [images.regular, images.toast] {
                let _ = DestroyIcon(image);
            }
        }
        let _ = KillTimer(Some(window), RETRY_TIMER);
        let _ = DestroyWindow(window);
        let _ = DestroyMenu(state.menu.take());
        if let Ok(instance) = GetModuleHandleW(None) {
            let _ = UnregisterClassW(CLASS_NAME, Some(instance.into()));
        }
    }
}

pub fn run(icons: &str, updates: &Receiver<Update>) {
    if let Err(e) = allow_waiting() {
        warn!("Couldn't let Explorer watch the tray thread: {e}");
        return;
    }
    if !wait_for_desktop(updates) {
        return;
    }
    STATE.with(|state| {
        state.images.replace(load_images(icons));
        state.icon.set(Some(Icon::Idle));
        state.tooltip.replace(NAME.into());
        let mut attempt = 0;
        while let Err(e) = create_menu().and_then(|menu| {
            state.menu.set(menu);
            create_window(state)
        }) {
            attempt += 1;
            error!("Couldn't create the tray window: {e}");
            warn!("Failed to create system tray (attempt {attempt})");
            let _ = unsafe { DestroyMenu(state.menu.take()) };
            if wait_for_stop(updates, Duration::from_secs(2)) {
                return;
            }
            if attempt == 30 {
                warn!("Failed to create system tray after retries");
                return;
            }
        }
        state.try_register();
        info!("System tray created");
        // Updates from before the tray existed are stale
        if !wait_for_stop(updates, Duration::ZERO) {
            THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
            run_loop(state, updates);
            THREAD.store(0, Ordering::Release);
        }
        destroy(state);
    });
}
