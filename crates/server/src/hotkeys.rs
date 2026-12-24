//! The global shortcuts that restore the displays and end all streams

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{info, warn};
use uuid::Uuid;
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LPARAM, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenSessionId, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeClientSessionId, PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_MESSAGE,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
    CreateProcessW, GetCurrentProcess, GetCurrentThreadId, OpenProcessToken, PROCESS_INFORMATION,
    STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::dhhost;
use crate::win::{self, borrow, own};

const UPDATE_HOTKEY: u32 = WM_APP + 1;

/// Hotkeys belong to the thread that registers them, which also gets their messages
fn run_restore_hotkey(ready: &mpsc::Sender<u32>) {
    let mut message = MSG::default();
    // The first call creates the thread's message queue
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    let _ = ready.send(unsafe { GetCurrentThreadId() });

    let mut current = (0, 0);
    let mut is_registered = false;
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        if message.message == WM_HOTKEY {
            info!("Restore hotkey triggered; reverting display configuration.");
            if !dhhost::terminate_all("restore_hotkey").virtual_displays_removed {
                warn!(
                    "Restore hotkey cleanup: one or more virtual displays could not be removed; session recovery remains disengaged."
                );
            }
        }
        let new = (message.wParam.0 as u32, message.lParam.0 as u32);
        if message.message != UPDATE_HOTKEY || new == current {
            continue;
        }
        if is_registered {
            let _ = unsafe { UnregisterHotKey(None, 1) };
            is_registered = false;
        }
        current = new;
        let (key, modifiers) = new;
        if key == 0 {
            continue;
        }
        let mut modifiers = HOT_KEY_MODIFIERS(modifiers);
        if modifiers.0 != 0 {
            modifiers |= MOD_NOREPEAT;
        }
        match unsafe { RegisterHotKey(None, 1, modifiers, key) } {
            Ok(()) => {
                is_registered = true;
                info!(
                    "Registered restore hotkey (VK {key}, modifiers 0x{:x}).",
                    modifiers.0
                );
            }
            Err(e) => warn!(
                "Failed to register restore hotkey (VK {key}): {}",
                e.code().0 & 0xFFFF
            ),
        }
    }
}

/// The key is a virtual-key code, 0 for none
#[unsafe(no_mangle)]
extern "C" fn rust_hotkeys_set_restore(key: i32, modifiers: u32) {
    static THREAD: Mutex<Option<u32>> = Mutex::new(None);
    static WARN: Once = Once::new();
    if win::is_running_as_system() {
        WARN.call_once(|| {
            warn!(
                "Restore hotkey registration may fail while running as SYSTEM (no interactive session)."
            );
        });
    }
    let key = key.max(0) as usize;
    let mut thread = THREAD.lock().unwrap_or_else(PoisonError::into_inner);
    if thread.is_none() && key != 0 {
        let (ready, started) = mpsc::channel();
        thread::spawn(move || run_restore_hotkey(&ready));
        *thread = started.recv().ok();
    }
    if let Some(thread) = *thread
        && let Err(e) = unsafe {
            PostThreadMessageW(
                thread,
                UPDATE_HOTKEY,
                WPARAM(key),
                LPARAM(modifiers as isize),
            )
        }
    {
        warn!(
            "Failed to post restore hotkey update: {}",
            e.code().0 & 0xFFFF
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Binding {
    key: u32,
    modifiers: u32,
}

impl Binding {
    /// Requires a modifier for this destructive shortcut. The MOD_* values exclude
    /// registration-only MOD_NOREPEAT.
    fn is_valid(self) -> bool {
        matches!(self.key, 0x30..=0x39 | 0x41..=0x5A | 0x70..=0x87)
            && matches!(self.modifiers, 1..=0xF)
    }
}

type TerminateStreams = unsafe extern "C" fn(
    context: *const c_void,
    is_authorized: unsafe extern "C" fn(context: *const c_void) -> bool,
);

struct Shortcut {
    binding: Binding,
    generation: u64,
    is_stopping: bool,
    worker: Option<JoinHandle<()>>,
}

static SHORTCUT: Mutex<Shortcut> = Mutex::new(Shortcut {
    binding: Binding {
        key: 0,
        modifiers: 0,
    },
    generation: 0,
    is_stopping: false,
    worker: None,
});
static CHANGED: Condvar = Condvar::new();

fn lock_shortcut() -> MutexGuard<'static, Shortcut> {
    SHORTCUT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Overlapped I/O on the pipe, whose buffers stay valid until it completed or was canceled
struct PendingIo<'a> {
    pipe: &'a OwnedHandle,
    event: OwnedHandle,
    overlapped: Box<OVERLAPPED>,
    byte: Box<[u8; 1]>,
    is_pending: bool,
}

impl PendingIo<'_> {
    fn new(pipe: &OwnedHandle) -> io::Result<PendingIo<'_>> {
        let event = own(unsafe { CreateEventW(None, true, false, None) }?);
        Ok(PendingIo {
            pipe,
            overlapped: Box::new(OVERLAPPED {
                hEvent: borrow(&event),
                ..Default::default()
            }),
            event,
            byte: Box::new([0]),
            is_pending: false,
        })
    }

    fn start(&mut self, result: windows::core::Result<()>) -> io::Result<()> {
        match result {
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => self.is_pending = true,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            result => result?,
        }
        Ok(())
    }

    /// The transferred bytes, none if it failed or is no longer wanted
    fn wait(mut self, mut is_wanted: impl FnMut() -> bool) -> Option<Box<[u8; 1]>> {
        while self.is_pending {
            match unsafe { WaitForSingleObject(borrow(&self.event), 100) } {
                WAIT_OBJECT_0 => {
                    self.is_pending = false;
                    let mut length = 0;
                    unsafe {
                        GetOverlappedResult(
                            borrow(self.pipe),
                            &*self.overlapped,
                            &mut length,
                            false,
                        )
                    }
                    .ok()?;
                }
                WAIT_TIMEOUT if is_wanted() => {}
                _ => return None,
            }
        }
        Some(std::mem::take(&mut self.byte))
    }
}

impl Drop for PendingIo<'_> {
    fn drop(&mut self) {
        if self.is_pending {
            let mut length = 0;
            unsafe {
                let _ = CancelIoEx(borrow(self.pipe), Some(&*self.overlapped));
                let _ =
                    GetOverlappedResult(borrow(self.pipe), &*self.overlapped, &mut length, true);
            }
        }
    }
}

/// The user's SID, if the token belongs to the session
fn get_user_sid(token: &OwnedHandle, session: u32) -> io::Result<String> {
    let token = borrow(token);
    let mut token_session = 0u32;
    let mut size = 0;
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&raw mut token_session).cast()),
            4,
            &mut size,
        )
    }?;
    if token_session != session {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
    let mut user = vec![0u64; (size as usize).div_ceil(8).max(size_of::<TOKEN_USER>() / 8)];
    let mut text = PWSTR::null();
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(user.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text)?;
        let sid = text.to_string();
        LocalFree(Some(HLOCAL(text.0.cast())));
        sid.map_err(|_| io::ErrorKind::InvalidData.into())
    }
}

/// A pipe only the user can write to
///
/// CreateFile always requests FILE_READ_ATTRIBUTES (0x80), which isn't in FILE_GENERIC_WRITE
/// (0x120116)
fn create_pipe(name: &str, user_sid: &str) -> io::Result<OwnedHandle> {
    let sddl = to_wide(&format!(
        "D:P(A;;GA;;;SY)(A;;0x120196;;;{user_sid})S:(ML;;NW;;;ME)"
    ));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let name = to_wide(name);
    let pipe = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            4096,
            0,
            Some(&attributes),
        )
    };
    let error = io::Error::last_os_error();
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    if pipe.is_invalid() {
        return Err(error);
    }
    Ok(own(pipe))
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

struct Helper<'a> {
    process: OwnedHandle,
    pid: u32,
    pipe: &'a OwnedHandle,
}

impl Helper<'_> {
    /// Launches the helper on the console user's desktop. The token is none when we aren't SYSTEM.
    fn launch<'a>(
        command: &str,
        directory: &Path,
        token: Option<&OwnedHandle>,
        pipe: &'a OwnedHandle,
    ) -> io::Result<Helper<'a>> {
        let mut command = to_wide(command);
        let command = Some(PWSTR(command.as_mut_ptr()));
        let directory: Vec<u16> = directory.as_os_str().encode_wide().chain([0]).collect();
        let directory = PCWSTR(directory.as_ptr());
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(w!("winsta0\\default").0.cast_mut()),
            ..Default::default()
        };
        let flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        let mut info = PROCESS_INFORMATION::default();
        if let Some(token) = token {
            let mut environment: *mut c_void = std::ptr::null_mut();
            unsafe {
                CreateEnvironmentBlock(&mut environment, Some(borrow(token)), false)?;
                let launched = CreateProcessAsUserW(
                    Some(borrow(token)),
                    PCWSTR::null(),
                    command,
                    None,
                    None,
                    false,
                    flags,
                    Some(environment),
                    directory,
                    &startup,
                    &mut info,
                );
                let _ = DestroyEnvironmentBlock(environment);
                launched?;
            }
        } else {
            unsafe {
                CreateProcessW(
                    PCWSTR::null(),
                    command,
                    None,
                    None,
                    false,
                    flags,
                    None,
                    directory,
                    &startup,
                    &mut info,
                )
            }?;
        }
        drop(own(info.hThread));
        Ok(Helper {
            process: own(info.hProcess),
            pid: info.dwProcessId,
            pipe,
        })
    }

    fn is_running(&self) -> bool {
        unsafe { WaitForSingleObject(borrow(&self.process), 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Helper<'_> {
    fn drop(&mut self) {
        let process = borrow(&self.process);
        unsafe {
            let _ = DisconnectNamedPipe(borrow(self.pipe));
            if WaitForSingleObject(process, 1500) == WAIT_TIMEOUT {
                let _ = TerminateProcess(process, 0);
                WaitForSingleObject(process, 1500);
            }
        }
    }
}

/// Whether the shortcut and the console session are still the ones the helper serves
#[derive(Clone, Copy)]
struct Scope {
    generation: u64,
    session: u32,
}

impl Scope {
    fn is_current(self) -> bool {
        let shortcut = lock_shortcut();
        !shortcut.is_stopping
            && shortcut.generation == self.generation
            && unsafe { WTSGetActiveConsoleSessionId() } == self.session
    }
}

unsafe extern "C" fn is_scope_current(scope: *const c_void) -> bool {
    unsafe { *scope.cast::<Scope>() }.is_current()
}

/// Runs a helper until the shortcut or the session changes. Whether it registered the shortcut.
fn run_helper(
    binding: Binding,
    scope: Scope,
    terminate_streams: TerminateStreams,
) -> io::Result<bool> {
    const READY: u8 = 1;
    const TERMINATE: u8 = 2;
    const HEARTBEAT: u8 = 3;
    const REGISTRATION_FAILED: u8 = 4;

    let is_system = win::is_running_as_system();
    let token = if is_system {
        win::get_user_token(true).ok_or(io::ErrorKind::PermissionDenied)?
    } else {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
        own(token)
    };
    let sid = get_user_sid(&token, scope.session)?;
    let pipe_name = format!(r"\\.\pipe\vibeshine_end_stream_{}", Uuid::new_v4().braced());
    let pipe = create_pipe(&pipe_name, &sid)?;
    let mut connection = PendingIo::new(&pipe)?;
    let connect = unsafe { ConnectNamedPipe(borrow(&pipe), Some(&mut *connection.overlapped)) };
    connection.start(connect)?;

    let executable = std::env::current_exe()?;
    let directory = executable.parent().ok_or(io::ErrorKind::NotFound)?;
    let command = format!(
        "\"{}\" \"{pipe_name}\" {} {} {}",
        directory
            .join("tools")
            .join("sunshine_end_stream_hotkey.exe")
            .display(),
        std::process::id(),
        binding.key,
        binding.modifiers
    );
    let helper = Helper::launch(&command, directory, is_system.then_some(&token), &pipe)
        .inspect_err(|e| warn!("End-stream hotkey helper could not be launched: {e}"))?;
    let is_wanted_until = |deadline: Instant| {
        let helper = &helper;
        move || Instant::now() < deadline && scope.is_current() && helper.is_running()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    if connection.wait(is_wanted_until(deadline)).is_none() {
        return Ok(false);
    }

    let (mut client_pid, mut client_session, mut helper_session) = (0, 0, 0);
    unsafe {
        ProcessIdToSessionId(helper.pid, &mut helper_session)?;
        GetNamedPipeClientProcessId(borrow(&pipe), &mut client_pid)?;
        GetNamedPipeClientSessionId(borrow(&pipe), &mut client_session)?;
    }
    if client_pid != helper.pid
        || client_session != scope.session
        || helper_session != scope.session
    {
        return Ok(false);
    }

    let mut is_ready = false;
    while scope.is_current() && helper.is_running() {
        let mut read = PendingIo::new(&pipe)?;
        let result = unsafe {
            ReadFile(
                borrow(&pipe),
                Some(&mut *read.byte),
                None,
                Some(&mut *read.overlapped),
            )
        };
        if read.start(result).is_err() {
            break;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let Some(message) = read.wait(is_wanted_until(deadline)) else {
            break;
        };
        if !scope.is_current() {
            break;
        }
        match message[0] {
            READY if !is_ready => {
                is_ready = true;
                info!(
                    "End-stream hotkey registered in interactive console session {}.",
                    scope.session
                );
            }
            REGISTRATION_FAILED => {
                warn!(
                    "End-stream shortcut registration failed; another application may own the combination."
                );
                break;
            }
            TERMINATE if is_ready => unsafe {
                terminate_streams((&raw const scope).cast(), is_scope_current);
            },
            HEARTBEAT => {}
            _ => break,
        }
    }
    Ok(is_ready)
}

fn supervise(terminate_streams: TerminateStreams) {
    let mut shortcut = lock_shortcut();
    while !shortcut.is_stopping {
        let binding = shortcut.binding;
        let scope = Scope {
            generation: shortcut.generation,
            session: unsafe { WTSGetActiveConsoleSessionId() },
        };
        let mut delay = Duration::from_millis(500);
        if binding.is_valid() && scope.session != 0 && scope.session != u32::MAX {
            drop(shortcut);
            let is_registered = run_helper(binding, scope, terminate_streams).unwrap_or(false);
            if !is_registered && scope.is_current() {
                warn!("End-stream hotkey unavailable; retrying the interactive helper.");
            }
            delay = Duration::from_secs(5);
            shortcut = lock_shortcut();
        }
        shortcut = CHANGED
            .wait_timeout_while(shortcut, delay, |shortcut| {
                !shortcut.is_stopping && shortcut.generation == scope.generation
            })
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// The key is a virtual-key code, 0 for none
#[unsafe(no_mangle)]
extern "C" fn rust_hotkeys_set_end_stream(key: i32, modifiers: u32) {
    let mut binding = Binding {
        key: key as u32,
        modifiers,
    };
    if key != 0 && !binding.is_valid() {
        warn!(
            "End-stream hotkey disabled: choose a letter, digit, or F1-F24 and at least one modifier."
        );
        binding.key = 0;
    }
    let mut shortcut = lock_shortcut();
    if shortcut.binding != binding {
        shortcut.binding = binding;
        shortcut.generation += 1;
        CHANGED.notify_all();
    }
}

/// Registers the end-stream shortcut through a helper in the console session until stopped.
/// Ending the streams must recheck is_authorized once it has waited for anything.
#[unsafe(no_mangle)]
extern "C" fn rust_hotkeys_start_end_stream(terminate_streams: TerminateStreams) {
    let mut shortcut = lock_shortcut();
    shortcut.is_stopping = false;
    shortcut.worker = Some(thread::spawn(move || supervise(terminate_streams)));
}

#[unsafe(no_mangle)]
extern "C" fn rust_hotkeys_stop_end_stream() {
    let worker = {
        let mut shortcut = lock_shortcut();
        shortcut.is_stopping = true;
        CHANGED.notify_all();
        shortcut.worker.take()
    };
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}
