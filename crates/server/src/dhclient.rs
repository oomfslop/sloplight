//! The server's end of the display helper's private control pipe: the preclaimed endpoint, one
//! connection at a time and the commands with their correlated replies

use std::collections::VecDeque;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use display::api::to_wide;
use display::protocol::*;
use display::types::SingleDisplayConfiguration;
use log::{debug, error, info, warn};
use parking_lot::{Mutex as TimedMutex, MutexGuard};
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE,
    HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    SE_KERNEL_OBJECT, SetSecurityInfo,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_TYPE_PIPE, GetFileType,
    PIPE_ACCESS_DUPLEX, ReadFile, WRITE_DAC, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeInfo, NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_SERVER_END, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::win;

const CONNECT_TIMEOUT_MS: i32 = 2000;
const SEND_TIMEOUT_MS: i32 = 5000;
const SHUTDOWN_IPC_TIMEOUT_MS: i32 = 500;
const APPLY_RESULT_TIMEOUT: Duration = Duration::from_secs(15);
// A refresh-only mode set on a virtual display serializes against the OS display stack: during
// an alt-tab mode change one apply was measured at ~6 s
const REFRESH_RATE_RESULT_TIMEOUT: Duration = Duration::from_millis(12000);
const REFRESH_RATE_CONNECT_TIMEOUT_MS: i32 = 600;
const SNAPSHOT_RESULT_TIMEOUT: Duration = Duration::from_millis(3000);
const STALE_CONNECTION_RETIRE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_BUFFERED_RESPONSES: usize = 32;
const RECEIVE_BUFFER: usize = 65536;
/// FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE: CreateFileW adds
/// FILE_READ_ATTRIBUTES for pipe clients anyway, and GENERIC_WRITE would also grant
/// FILE_CREATE_PIPE_INSTANCE
const CLIENT_DATA_ACCESS: u32 = 0x0010_0083;

static SHUTDOWN_REQUESTED: OnceLock<extern "C" fn() -> bool> = OnceLock::new();

pub fn init(shutdown_requested: extern "C" fn() -> bool) {
    let _ = SHUTDOWN_REQUESTED.set(shutdown_requested);
}

pub fn is_shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED
        .get()
        .is_some_and(|requested| requested())
}

fn get_connect_timeout() -> i32 {
    if is_shutdown_requested() {
        SHUTDOWN_IPC_TIMEOUT_MS
    } else {
        CONNECT_TIMEOUT_MS
    }
}

fn get_send_timeout() -> i32 {
    if is_shutdown_requested() {
        SHUTDOWN_IPC_TIMEOUT_MS
    } else {
        SEND_TIMEOUT_MS
    }
}

/// None never expires
pub type Deadline = Option<Instant>;

fn get_remaining_ms(deadline: Deadline) -> i32 {
    deadline.map_or(i32::MAX, |deadline| {
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32
    })
}

fn is_expired(deadline: Deadline) -> bool {
    get_remaining_ms(deadline) <= 0
}

fn earliest(deadline: Deadline, other: Instant) -> Instant {
    deadline.map_or(other, |deadline| deadline.min(other))
}

fn after_ms(ms: i32) -> Instant {
    Instant::now() + Duration::from_millis(ms.max(0) as u64)
}

/// Locks in slices of at most 100 ms until cancelled or past the deadline
fn lock_until<'a, T>(
    mutex: &'a TimedMutex<T>,
    deadline: Deadline,
    cancelled: &dyn Fn() -> bool,
) -> Option<MutexGuard<'a, T>> {
    loop {
        if cancelled() {
            return None;
        }
        let remaining = get_remaining_ms(deadline);
        if remaining <= 0 {
            return None;
        }
        if let Some(guard) = mutex.try_lock_for(Duration::from_millis(remaining.min(100) as u64)) {
            return Some(guard);
        }
    }
}

enum Received {
    Frame(Vec<u8>),
    Timeout,
    Failed,
}

/// One connected instance of the endpoint, framed like the helper's end
struct Pipe {
    handle: OwnedHandle,
    connected: AtomicBool,
    received: Mutex<Vec<u8>>,
}

// Overlapped I/O on the handle is safe from several threads, each with its own OVERLAPPED
unsafe impl Send for Pipe {}
unsafe impl Sync for Pipe {}

enum Io {
    Done(u32),
    Timeout,
    /// The operation didn't start
    Rejected(WIN32_ERROR),
    Failed(WIN32_ERROR),
    WaitFailed,
}

impl Pipe {
    fn raw(&self) -> HANDLE {
        win::borrow(&self.handle)
    }

    /// One overlapped operation; a timed out one is cancelled and its result dropped
    fn run_io(
        &self,
        timeout_ms: u32,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Option<Io> {
        let event = win::own(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?);
        let mut overlapped = OVERLAPPED {
            hEvent: win::borrow(&event),
            ..Default::default()
        };
        let mut transferred = 0;
        if start(&mut overlapped).is_ok() {
            let _ =
                unsafe { GetOverlappedResult(self.raw(), &overlapped, &mut transferred, false) };
            return Some(Io::Done(transferred));
        }
        let error = unsafe { GetLastError() };
        if error != ERROR_IO_PENDING {
            return Some(Io::Rejected(error));
        }
        let status = unsafe { WaitForSingleObject(win::borrow(&event), timeout_ms) };
        if status == WAIT_TIMEOUT {
            let _ = unsafe { CancelIoEx(self.raw(), Some(&overlapped)) };
            let _ = unsafe { GetOverlappedResult(self.raw(), &overlapped, &mut transferred, true) };
            return Some(Io::Timeout);
        }
        if status != WAIT_OBJECT_0 {
            let _ = unsafe { CancelIoEx(self.raw(), Some(&overlapped)) };
            let _ = unsafe { GetOverlappedResult(self.raw(), &overlapped, &mut transferred, true) };
            return Some(Io::WaitFailed);
        }
        Some(
            match unsafe { GetOverlappedResult(self.raw(), &overlapped, &mut transferred, false) } {
                Ok(()) => Io::Done(transferred),
                Err(_) => Io::Failed(unsafe { GetLastError() }),
            },
        )
    }

    fn send(&self, message: &[u8], timeout_ms: i32) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return false;
        }
        let mut frame = (message.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(message);
        let raw = self.raw();
        let Some(result) = self.run_io(timeout_ms.max(0) as u32, |overlapped| unsafe {
            WriteFile(raw, Some(&frame), None, Some(overlapped))
        }) else {
            error!(
                "Failed to create I/O context for send operation, error={}",
                unsafe { GetLastError() }.0
            );
            return false;
        };
        match result {
            Io::Done(written) => written as usize == frame.len(),
            Io::Timeout => {
                warn!("Send operation timed out after {timeout_ms}ms");
                false
            }
            Io::Rejected(error) | Io::Failed(error) if error == ERROR_BROKEN_PIPE => {
                warn!("Pipe broken during WriteFile (ERROR_BROKEN_PIPE)");
                self.connected.store(false, Ordering::Release);
                false
            }
            Io::Rejected(error) => {
                error!("WriteFile failed ({}) in WinPipe::send", error.0);
                false
            }
            Io::Failed(error) => {
                if error != ERROR_OPERATION_ABORTED {
                    error!("GetOverlappedResult failed in send, error={}", error.0);
                }
                false
            }
            Io::WaitFailed => false,
        }
    }

    fn receive_bytes(&self, buffer: &mut [u8], timeout_ms: i32) -> Option<Result<usize, ()>> {
        if !self.connected.load(Ordering::Acquire) {
            return Some(Err(()));
        }
        let raw = self.raw();
        let result = self.run_io(timeout_ms.max(0) as u32, |overlapped| unsafe {
            ReadFile(raw, Some(buffer), None, Some(overlapped))
        });
        match result? {
            Io::Done(count) => Some(Ok(count as usize)),
            Io::Timeout => None,
            Io::Rejected(error) if error == ERROR_BROKEN_PIPE => {
                warn!("Pipe broken during ReadFile (ERROR_BROKEN_PIPE)");
                self.connected.store(false, Ordering::Release);
                Some(Err(()))
            }
            // Unlike after a wait, these keep the pipe connected
            Io::Rejected(error) => {
                error!("ReadFile failed in receive, error={}", error.0);
                Some(Err(()))
            }
            Io::Failed(error)
                if [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, ERROR_NO_DATA]
                    .contains(&error) =>
            {
                warn!("IPC pipe connection to helper process was lost.");
                self.connected.store(false, Ordering::Release);
                Some(Err(()))
            }
            Io::Failed(error) => {
                if error != ERROR_OPERATION_ABORTED {
                    error!("GetOverlappedResult failed in receive, error={}", error.0);
                }
                Some(Err(()))
            }
            Io::WaitFailed => Some(Err(())),
        }
    }

    /// Frames over 64 KiB never fit the receive buffer and stay queued, like the C++ client's
    fn take_frame(received: &mut Vec<u8>) -> Option<Vec<u8>> {
        while received.len() >= 4 {
            let length = u32::from_le_bytes(received[..4].try_into().unwrap()) as usize;
            // Resynchronizes past stray unframed bytes
            if length == 0 || length > MAX_FRAME {
                received.remove(0);
                continue;
            }
            if received.len() < 4 + length || length > RECEIVE_BUFFER {
                return None;
            }
            let frame = received[4..4 + length].to_vec();
            received.drain(..4 + length);
            return Some(frame);
        }
        None
    }

    fn receive(&self, timeout_ms: i32) -> Received {
        let mut received = self.received.lock().unwrap();
        if let Some(frame) = Self::take_frame(&mut received) {
            return Received::Frame(frame);
        }
        let mut buffer = vec![0u8; RECEIVE_BUFFER];
        let mut timeout_ms = timeout_ms;
        loop {
            match self.receive_bytes(&mut buffer, timeout_ms) {
                Some(Ok(0)) | Some(Err(())) => return Received::Failed,
                Some(Ok(count)) => {
                    received.extend_from_slice(&buffer[..count]);
                    if let Some(frame) = Self::take_frame(&mut received) {
                        return Received::Frame(frame);
                    }
                    timeout_ms = 0;
                }
                None => {
                    return Self::take_frame(&mut received)
                        .map_or(Received::Timeout, Received::Frame);
                }
            }
        }
    }

    fn connect(&self, timeout_ms: i32) {
        let raw = self.raw();
        let wait = if timeout_ms > 0 {
            timeout_ms as u32
        } else {
            5000
        };
        let result = self.run_io(wait, |overlapped| unsafe {
            ConnectNamedPipe(raw, Some(overlapped))
        });
        let connected = match result {
            None => {
                error!(
                    "Failed to create I/O context for connection, error={}",
                    unsafe { GetLastError() }.0
                );
                false
            }
            Some(Io::Done(_)) => true,
            Some(Io::Rejected(error)) if error == ERROR_PIPE_CONNECTED => true,
            // Expected while polling for the helper
            Some(Io::Timeout) => false,
            Some(Io::Rejected(error)) => {
                error!("ConnectNamedPipe failed, error={}", error.0);
                false
            }
            Some(Io::Failed(error)) => {
                if error != ERROR_OPERATION_ABORTED {
                    error!("GetOverlappedResult failed in connect, error={}", error.0);
                }
                false
            }
            Some(Io::WaitFailed) => {
                error!(
                    "ConnectNamedPipe wait failed, error={}",
                    unsafe { GetLastError() }.0
                );
                false
            }
        };
        if connected {
            self.connected.store(true, Ordering::Release);
        }
    }

    fn get_peer_process_id(&self) -> Option<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(self.raw(), &mut pid) }.ok()?;
        (pid != 0).then_some(pid)
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = unsafe { CancelIoEx(self.raw(), None) };
        let _ = unsafe { DisconnectNamedPipe(self.raw()) };
    }
}

fn is_server_pipe(handle: HANDLE) -> bool {
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        error!("Preclaimed display-helper IPC handle is not a pipe.");
        return false;
    }
    let mut flags = NAMED_PIPE_MODE(0);
    if unsafe { GetNamedPipeInfo(handle, Some(&mut flags), None, None, None) }.is_err()
        || flags.0 & PIPE_SERVER_END.0 == 0
    {
        error!("Preclaimed display-helper IPC handle is not a server endpoint.");
        return false;
    }
    true
}

/// A connection of the expected process on a duplicate of the endpoint, which stays owned
fn accept_client(
    server: &OwnedHandle,
    expected_pid: u32,
    cancelled: &dyn Fn() -> bool,
    deadline: Instant,
) -> Option<Pipe> {
    if expected_pid == 0 {
        return None;
    }
    while !cancelled() && Instant::now() < deadline {
        let master = win::borrow(server);
        if !is_server_pipe(master) {
            return None;
        }
        let mut duplicate = HANDLE::default();
        if let Err(e) = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                master,
                GetCurrentProcess(),
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        } {
            error!(
                "Unable to duplicate preclaimed display-helper IPC handle, error={}",
                e.code().0 & 0xFFFF
            );
            return None;
        }
        let pipe = Pipe {
            handle: win::own(duplicate),
            connected: AtomicBool::new(false),
            received: Mutex::default(),
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        pipe.connect(remaining.clamp(1, 100) as i32);
        if pipe.is_connected() && pipe.get_peer_process_id() == Some(expected_pid) {
            return Some(pipe);
        }
    }
    None
}

struct Endpoint {
    name: String,
    server: Option<Arc<OwnedHandle>>,
}

static ENDPOINT: Mutex<Endpoint> = Mutex::new(Endpoint {
    name: String::new(),
    server: None,
});
static ENDPOINT_GENERATION: AtomicU64 = AtomicU64::new(0);
static EXPECTED_PID: AtomicU32 = AtomicU32::new(0);

/// The transport, its acknowledged APPLY and its buffered replies; a retired connection's
/// reader can never touch the state of the one that replaced it
struct Session {
    pipe: Pipe,
    generation: u64,
    endpoint_generation: u64,
    configured_apply_id: AtomicU64,
    apply_acknowledged: AtomicBool,
    reader: TimedMutex<()>,
    inbox: Mutex<VecDeque<Vec<u8>>>,
}

// Connection ownership, byte-pipe writes and response reads have different lifetimes: an APPLY
// can wait for its whole envelope while control writes keep a short write lease. Order: write,
// then connection.
static CONNECTION: TimedMutex<Option<Arc<Session>>> = TimedMutex::new(None);
static WRITE: TimedMutex<()> = TimedMutex::new(());
/// The current session's, zero without one
static CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Incrementing it releases an older APPLY waiter before it can take the reply of the command
/// that superseded it
static APPLY_WAIT_GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_APPLY_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_AUXILIARY_ID: AtomicU64 = AtomicU64::new(1);
static LAST_LOG_LEVEL: Mutex<Option<u8>> = Mutex::new(None);

fn is_current(session: &Session) -> bool {
    EXPECTED_PID.load(Ordering::Acquire) != 0
        && ENDPOINT_GENERATION.load(Ordering::Acquire) == session.endpoint_generation
        && CONNECTION_GENERATION.load(Ordering::Acquire) == session.generation
}

fn is_same(guard: &Option<Arc<Session>>, session: &Arc<Session>) -> bool {
    guard.as_ref().is_some_and(|s| Arc::ptr_eq(s, session))
}

fn retire_locked(connection: &mut Option<Arc<Session>>) -> Option<Arc<Session>> {
    let retired = connection.take();
    if retired.is_some() {
        CONNECTION_GENERATION.store(0, Ordering::Release);
    }
    retired
}

fn reset_log_level_cache() {
    *LAST_LOG_LEVEL.lock().unwrap() = None;
}

pub fn set_expected_process_id(pid: u32) {
    EXPECTED_PID.store(pid, Ordering::Release);
}

/// Replaces the endpoint and unbinds the helper process; None clears it
fn set_endpoint(name: String, server: Option<OwnedHandle>) {
    let _write = WRITE.lock();
    let mut connection = CONNECTION.lock();
    {
        let mut endpoint = ENDPOINT.lock().unwrap();
        endpoint.name = name;
        endpoint.server = server.map(Arc::new);
        ENDPOINT_GENERATION.fetch_add(1, Ordering::Release);
    }
    EXPECTED_PID.store(0, Ordering::Release);
    if retire_locked(&mut connection).is_some() {
        reset_log_level_cache();
    }
}

pub fn clear_endpoint() {
    set_endpoint(String::new(), None);
}

/// Preclaims the named endpoint as its first instance; SYSTEM alone may open it until
/// `authorize_client`
pub fn create_endpoint(name: &str) -> bool {
    let full_name = to_wide(&format!(r"\\.\pipe\{name}"));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let system = win::is_running_as_system();
    if system {
        let sddl = to_wide("D:(A;;GA;;;SY)");
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .is_err()
        {
            error!("Failed to init security descriptor");
            clear_endpoint();
            return false;
        }
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(full_name.as_ptr()),
            PIPE_ACCESS_DUPLEX
                | FILE_FLAG_OVERLAPPED
                | FILE_FLAG_FIRST_PIPE_INSTANCE
                | windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(WRITE_DAC.0),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            system.then_some(&attributes as *const _),
        )
    };
    if system {
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    }
    if handle.is_invalid() {
        error!("CreateNamedPipeW failed ({})", unsafe { GetLastError() }.0);
        clear_endpoint();
        return false;
    }
    set_endpoint(name.to_owned(), Some(win::own(handle)));
    true
}

/// Lets the child's user, SYSTEM and Administrators connect, and nobody else
pub fn authorize_client(child: HANDLE) -> bool {
    let Some(server) = ENDPOINT.lock().unwrap().server.clone() else {
        return false;
    };
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(child, TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let token = win::own(token);
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(win::borrow(&token), TokenUser, None, 0, &mut size) };
    if size == 0 {
        return false;
    }
    let mut user = vec![0u64; (size as usize).div_ceil(8)];
    if unsafe {
        GetTokenInformation(
            win::borrow(&token),
            TokenUser,
            Some(user.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    }
    .is_err()
    {
        return false;
    }
    let mut sid = PWSTR::null();
    if unsafe { ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) }
        .is_err()
    {
        return false;
    }
    let sddl = format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{CLIENT_DATA_ACCESS:x};;;{})",
        unsafe { sid.to_string() }.unwrap_or_default()
    );
    unsafe { LocalFree(Some(HLOCAL(sid.0.cast()))) };
    let sddl = to_wide(&sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .is_err()
    {
        return false;
    }
    let (mut present, mut defaulted) = Default::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let applied =
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) }
            .is_ok()
            && present.as_bool()
            && !dacl.is_null()
            && unsafe {
                SetSecurityInfo(
                    win::borrow(&server),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl),
                    None,
                )
            }
            .is_ok();
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    applied
}

fn send_message(pipe: &Pipe, kind: u8, payload: &[u8], timeout_ms: Option<i32>) -> bool {
    let observer = matches!(
        kind,
        BORROW_ACQUIRE | BORROW_RELEASE | PING | LOG_LEVEL | RECOVERY_STATUS
    );
    let _scope = if observer {
        None
    } else {
        match GATE.enter(false, &|| false) {
            Some(scope) => Some(scope),
            None => return false,
        }
    };
    let quiet = kind == PING || kind == LOG_LEVEL;
    if !quiet {
        info!(
            "Display helper IPC: sending frame type={kind}, payload_len={}",
            payload.len()
        );
    }
    let mut message = Vec::with_capacity(1 + payload.len());
    message.push(kind);
    message.extend_from_slice(payload);
    let sent = pipe.send(&message, timeout_ms.unwrap_or_else(get_send_timeout));
    if !quiet {
        info!("Display helper IPC: send result={sent}");
    }
    sent
}

fn is_bufferable(kind: u8) -> bool {
    matches!(
        kind,
        APPLY_RESULT
            | VERIFICATION_RESULT
            | REFRESH_RATE_RESULT
            | SNAPSHOT_RESULT
            | RECOVERY_STATUS_RESULT
            | BORROW_ACQUIRE_RESULT
            | BORROW_RELEASE_RESULT
    )
}

fn buffer_response(session: &Session, frame: &[u8]) {
    if frame.first().is_none_or(|&kind| !is_bufferable(kind)) {
        return;
    }
    let mut inbox = session.inbox.lock().unwrap();
    if inbox.len() == MAX_BUFFERED_RESPONSES {
        inbox.pop_front();
    }
    inbox.push_back(frame.to_vec());
}

fn take_buffered(session: &Session, kind: u8, matches: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    let mut inbox = session.inbox.lock().unwrap();
    let index = inbox
        .iter()
        .position(|frame| frame.first() == Some(&kind) && matches(frame))?;
    inbox.remove(index)
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn get_response_id(frame: &[u8]) -> Option<u64> {
    (frame.len() >= 10).then(|| read_u64(frame, 2))
}

/// Ensures a connection while holding the connection lock
fn ensure_connected_locked(
    connection: &mut Option<Arc<Session>>,
    connect_timeout_ms: Option<i32>,
    cancelled: &dyn Fn() -> bool,
    deadline: Deadline,
) -> bool {
    if is_shutdown_requested() || cancelled() {
        return false;
    }
    let expected_pid = EXPECTED_PID.load(Ordering::Acquire);
    let (name, server, endpoint_generation) = {
        let endpoint = ENDPOINT.lock().unwrap();
        (
            endpoint.name.clone(),
            endpoint.server.clone(),
            ENDPOINT_GENERATION.load(Ordering::Relaxed),
        )
    };
    if expected_pid != 0
        && connection.as_ref().is_some_and(|session| {
            session.pipe.is_connected() && session.endpoint_generation == endpoint_generation
        })
    {
        return true;
    }
    if retire_locked(connection).is_some() {
        reset_log_level_cache();
    }
    if expected_pid == 0 {
        error!("Display helper IPC: refusing an unbound helper connection.");
        return false;
    }
    let Some(server) = server.filter(|_| !name.is_empty()) else {
        error!("Display helper IPC: refusing a connection without a preclaimed private endpoint.");
        return false;
    };
    debug!("Display helper IPC: connecting to preclaimed private endpoint.");
    let connect_deadline = earliest(
        deadline,
        after_ms(connect_timeout_ms.unwrap_or_else(get_connect_timeout)),
    );
    let connect = || {
        if cancelled() || is_expired(Some(connect_deadline)) {
            return None;
        }
        let pipe = accept_client(
            &server,
            expected_pid,
            &|| cancelled() || EXPECTED_PID.load(Ordering::Acquire) != expected_pid,
            connect_deadline,
        )?;
        if cancelled()
            || is_expired(Some(connect_deadline))
            || EXPECTED_PID.load(Ordering::Acquire) != expected_pid
            || ENDPOINT_GENERATION.load(Ordering::Acquire) != endpoint_generation
        {
            return None;
        }
        let generation = NEXT_CONNECTION_GENERATION.fetch_add(1, Ordering::AcqRel);
        CONNECTION_GENERATION.store(generation, Ordering::Release);
        Some(Arc::new(Session {
            pipe,
            generation,
            endpoint_generation,
            configured_apply_id: AtomicU64::new(0),
            apply_acknowledged: AtomicBool::new(false),
            reader: TimedMutex::new(()),
            inbox: Mutex::default(),
        }))
    };
    match connect() {
        Some(session) => {
            *connection = Some(session);
            true
        }
        None => {
            warn!("Display helper IPC: connection failed");
            false
        }
    }
}

fn lock_connection_cancellable(
    cancelled: &dyn Fn() -> bool,
) -> Option<MutexGuard<'static, Option<Arc<Session>>>> {
    loop {
        if let Some(guard) = CONNECTION.try_lock_for(Duration::from_millis(100)) {
            return (!cancelled()).then_some(guard);
        }
        if cancelled() {
            return None;
        }
    }
}

fn get_connected_session(
    connect_timeout_ms: Option<i32>,
    cancelled: &dyn Fn() -> bool,
) -> Option<Arc<Session>> {
    let mut connection = lock_connection_cancellable(cancelled)?;
    ensure_connected_locked(&mut connection, connect_timeout_ms, cancelled, None)
        .then(|| connection.clone())
        .flatten()
}

fn get_connected_session_within(
    deadline: Instant,
    connect_timeout_cap_ms: i32,
    cancelled: &dyn Fn() -> bool,
) -> Option<Arc<Session>> {
    let mut connection = lock_until(&CONNECTION, Some(deadline), cancelled)?;
    if cancelled() {
        return None;
    }
    let remaining = get_remaining_ms(Some(deadline));
    (remaining > 0
        && ensure_connected_locked(
            &mut connection,
            Some(connect_timeout_cap_ms.min(remaining)),
            cancelled,
            Some(deadline),
        ))
    .then(|| connection.clone())
    .flatten()
}

fn get_current_session() -> Option<Arc<Session>> {
    CONNECTION.lock().clone()
}

/// Cache-only, for probes whose budget can't afford connecting
fn get_cached_session_within(deadline: Instant) -> Option<Arc<Session>> {
    let remaining = get_remaining_ms(Some(deadline));
    if remaining <= 0 {
        return None;
    }
    CONNECTION
        .try_lock_for(Duration::from_millis(remaining as u64))?
        .clone()
        .filter(|session| session.pipe.is_connected())
}

fn lock_reader<'a>(
    session: &'a Session,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Option<MutexGuard<'a, ()>> {
    lock_until(&session.reader, Some(deadline), &|| {
        cancelled() || !is_current(session)
    })
    .filter(|_| !cancelled() && is_current(session))
}

fn begin_apply_wait_cancellable(cancelled: &dyn Fn() -> bool) -> Option<u64> {
    let _write = loop {
        if let Some(guard) = WRITE.try_lock_for(Duration::from_millis(100)) {
            break guard;
        }
        if cancelled() {
            return None;
        }
    };
    (!cancelled()).then(|| APPLY_WAIT_GENERATION.fetch_add(1, Ordering::AcqRel) + 1)
}

fn begin_apply_wait() -> u64 {
    begin_apply_wait_cancellable(&|| false).unwrap()
}

fn begin_apply_wait_within(deadline: Instant, cancelled: &dyn Fn() -> bool) -> Option<u64> {
    let _write = lock_until(&WRITE, Some(deadline), cancelled)?;
    (!cancelled() && !is_expired(Some(deadline)))
        .then(|| APPLY_WAIT_GENERATION.fetch_add(1, Ordering::AcqRel) + 1)
}

/// The connection generation the frame went out on
fn send_serialized(
    session: Option<&Arc<Session>>,
    kind: u8,
    payload: &[u8],
    timeout_ms: Option<i32>,
    expected_wait: Option<u64>,
    cancelled: &dyn Fn() -> bool,
) -> Option<u64> {
    let session = session?;
    let _write = loop {
        if let Some(guard) = WRITE.try_lock_for(Duration::from_millis(100)) {
            break guard;
        }
        if cancelled() {
            return None;
        }
    };
    if cancelled() {
        return None;
    }
    // Held through the write so the expected generation can't change in between
    let connection = lock_connection_cancellable(cancelled)?;
    if !is_same(&connection, session)
        || !is_current(session)
        || expected_wait.is_some_and(|w| APPLY_WAIT_GENERATION.load(Ordering::Acquire) != w)
    {
        return None;
    }
    send_message(&session.pipe, kind, payload, timeout_ms).then_some(session.generation)
}

struct Within<'a> {
    deadline: Instant,
    expected_wait: Option<u64>,
    timeout_cap_ms: Option<i32>,
    cancelled: &'a dyn Fn() -> bool,
}

impl<'a> Within<'a> {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            expected_wait: None,
            timeout_cap_ms: None,
            cancelled: &|| false,
        }
    }
}

/// The connection generation the frame went out on; attempted is set once the write starts
fn send_serialized_within(
    session: Option<&Arc<Session>>,
    kind: u8,
    payload: &[u8],
    within: &Within,
    attempted: &mut bool,
) -> Option<u64> {
    *attempted = false;
    let session = session?;
    let cancelled = within.cancelled;
    let _write = lock_until(&WRITE, Some(within.deadline), cancelled)?;
    let connection = lock_until(&CONNECTION, Some(within.deadline), cancelled)?;
    if cancelled()
        || !is_same(&connection, session)
        || !is_current(session)
        || within
            .expected_wait
            .is_some_and(|w| APPLY_WAIT_GENERATION.load(Ordering::Acquire) != w)
    {
        return None;
    }
    let mut timeout_ms = get_remaining_ms(Some(within.deadline));
    if let Some(cap) = within.timeout_cap_ms {
        timeout_ms = timeout_ms.min(cap);
    }
    *attempted = timeout_ms > 0;
    (timeout_ms > 0 && send_message(&session.pipe, kind, payload, Some(timeout_ms)))
        .then_some(session.generation)
}

fn send_within(
    session: Option<&Arc<Session>>,
    kind: u8,
    payload: &[u8],
    within: &Within,
) -> Option<u64> {
    send_serialized_within(session, kind, payload, within, &mut false)
}

fn drop_connection_if_current(session: &Arc<Session>, reason: &str, deadline: Deadline) {
    fn lock<T>(mutex: &TimedMutex<T>, deadline: Deadline) -> Option<MutexGuard<'_, T>> {
        if deadline.is_none() {
            return Some(mutex.lock());
        }
        let remaining = get_remaining_ms(deadline);
        (remaining > 0)
            .then(|| mutex.try_lock_for(Duration::from_millis(remaining as u64)))
            .flatten()
    }
    let retired = (|| {
        let _write = lock(&WRITE, deadline)?;
        let mut connection = lock(&CONNECTION, deadline)?;
        if !is_same(&connection, session) {
            return None;
        }
        warn!("Display helper IPC: dropping cached connection after {reason}");
        retire_locked(&mut connection)
    })();
    // Old readers own their session and see the retirement before their next receive
    if retired.is_some() {
        reset_log_level_cache();
    }
}

pub fn reset_connection_cancellable(cancelled: &dyn Fn() -> bool, deadline: Deadline) -> bool {
    let retired = {
        // The wait generation change and the retirement are one decision: a fresh APPLY either
        // wins before the reset or sees the new session
        let Some(_write) = lock_until(&WRITE, deadline, cancelled) else {
            return false;
        };
        if cancelled() || is_expired(deadline) {
            return false;
        }
        let Some(mut connection) = lock_until(&CONNECTION, deadline, cancelled) else {
            return false;
        };
        if cancelled() || is_expired(deadline) {
            return false;
        }
        APPLY_WAIT_GENERATION.fetch_add(1, Ordering::AcqRel);
        if connection.is_some() {
            debug!("Display helper IPC: resetting cached connection");
        }
        retire_locked(&mut connection)
    };
    if retired.is_some() {
        reset_log_level_cache();
    }
    true
}

struct Awaited {
    kind: u8,
    /// None logs nothing about the wait
    label: Option<&'static str>,
    id: u64,
}

/// The reply of the awaited kind with the request ID, buffering replies for other requests
fn await_reply(
    session: &Session,
    awaited: &Awaited,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    let matches = |frame: &[u8]| get_response_id(frame) == Some(awaited.id);
    while Instant::now() < deadline {
        if cancelled() {
            return None;
        }
        if let Some(frame) = take_buffered(session, awaited.kind, matches) {
            return (!cancelled()).then_some(frame);
        }
        let remaining = get_remaining_ms(Some(deadline));
        let frame = match session.pipe.receive(remaining.clamp(1, 100)) {
            Received::Timeout => continue,
            _ if cancelled() => return None,
            Received::Failed => {
                if let Some(label) = awaited.label {
                    error!("Display helper IPC: failed waiting for {label} (pipe error)");
                }
                return None;
            }
            Received::Frame(frame) => frame,
        };
        let kind = frame[0];
        if kind == awaited.kind {
            if matches(&frame) {
                return Some(frame);
            }
            if awaited.kind == APPLY_RESULT {
                debug!("Display helper IPC: preserving APPLY result for another request.");
                buffer_response(session, &frame);
            } else if let Some(id) = get_response_id(&frame) {
                debug!("Display helper IPC: preserving reply type={kind} for request={id}");
                buffer_response(session, &frame);
            } else if awaited.kind == VERIFICATION_RESULT {
                warn!(
                    "Display helper IPC: ignoring uncorrelated verification result from an older helper protocol."
                );
            } else {
                debug!("Display helper IPC: ignoring uncorrelated reply type={kind}.");
            }
            continue;
        }
        if kind == PING {
            continue;
        }
        if is_bufferable(kind) {
            buffer_response(session, &frame);
            continue;
        }
        if let Some(label) = awaited.label {
            debug!(
                "Display helper IPC: ignoring unexpected message type={kind} while awaiting {label}"
            );
        }
    }
    if let Some(label) = awaited.label {
        error!("Display helper IPC: timed out waiting for {label} acknowledgement");
    }
    None
}

fn read_apply_result(session: &Session, frame: &[u8]) -> bool {
    session.apply_acknowledged.store(true, Ordering::Release);
    let success = frame[1] != 0;
    if !success && frame.len() > 10 {
        error!(
            "Display helper reported APPLY failure: {}",
            String::from_utf8_lossy(&frame[10..])
        );
    }
    success
}

pub fn wait_for_verification(
    timeout_ms: i32,
    cancelled: &dyn Fn() -> bool,
    request_id: u64,
    wait_generation: u64,
    connection_generation: u64,
) -> Option<bool> {
    if request_id == 0 || wait_generation == 0 || connection_generation == 0 {
        return None;
    }
    let superseded = || {
        APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation
            || CONNECTION_GENERATION.load(Ordering::Acquire) != connection_generation
    };
    if superseded() {
        return None;
    }
    let deadline = after_ms(timeout_ms);
    let cancelled = || cancelled() || superseded();
    let mut session = None;
    while !cancelled() {
        let remaining = get_remaining_ms(Some(deadline));
        if remaining <= 0 {
            return None;
        }
        let Some(connection) =
            CONNECTION.try_lock_for(Duration::from_millis(remaining.min(100) as u64))
        else {
            continue;
        };
        if CONNECTION_GENERATION.load(Ordering::Acquire) == connection_generation {
            session = connection.clone();
        }
        break;
    }
    let Some(session) = session.filter(|s| is_current(s) && !cancelled()) else {
        debug!(
            "Display helper IPC: verification wait aborted - connection changed or request superseded."
        );
        return None;
    };
    let _reader = lock_reader(&session, deadline, &cancelled)?;
    if get_remaining_ms(Some(deadline)) <= 0 {
        return None;
    }
    let frame = await_reply(
        &session,
        &Awaited {
            kind: VERIFICATION_RESULT,
            label: Some("verification result"),
            id: request_id,
        },
        deadline,
        &|| {
            let stop = cancelled() || !is_current(&session);
            if stop {
                debug!("Display helper IPC: verification wait cancelled by a newer APPLY");
            }
            stop
        },
    )?;
    Some(frame[1] != 0)
}

pub fn send_log_level(level: i32) -> bool {
    let level = level.clamp(0, 6) as u8;
    if *LAST_LOG_LEVEL.lock().unwrap() == Some(level) {
        return true;
    }
    let session = get_connected_session(None, &|| false);
    if send_serialized(session.as_ref(), LOG_LEVEL, &[level], None, None, &|| false).is_some() {
        *LAST_LOG_LEVEL.lock().unwrap() = Some(level);
        return true;
    }
    false
}

pub fn has_acknowledged_apply() -> bool {
    get_current_session().is_some_and(|s| s.apply_acknowledged.load(Ordering::Acquire))
}

/// Reactivates the verified session's exact target; the helper keeps its latest configuration
pub fn send_owned_reactivation(
    device_id: &str,
    cancelled: &dyn Fn() -> bool,
    timeout_ms: i32,
) -> bool {
    if device_id.is_empty() || !has_acknowledged_apply() {
        return false;
    }
    let Some(owner) = get_current_session() else {
        return false;
    };
    let owner_id = owner.configured_apply_id.load(Ordering::Acquire);
    if owner_id == 0 || owner.generation == 0 {
        return false;
    }
    let mut payload = serde_json::to_value(SingleDisplayConfiguration {
        device_id: device_id.to_owned(),
        ..Default::default()
    })
    .unwrap();
    payload["sunshine_reactivate_of"] = json!(owner_id);
    let deadline = after_ms(timeout_ms);
    let apply_timeout = get_remaining_ms(Some(deadline));
    if apply_timeout <= 0 {
        return false;
    }
    let Some(sent) = send_apply(&payload.to_string(), cancelled, apply_timeout, true) else {
        return false;
    };
    if sent.connection_generation != owner.generation {
        return false;
    }
    let verification_timeout = get_remaining_ms(Some(deadline));
    verification_timeout > 0
        && wait_for_verification(
            verification_timeout,
            cancelled,
            sent.request_id,
            sent.wait_generation,
            sent.connection_generation,
        )
        .unwrap_or(false)
}

#[repr(C)]
#[derive(Default)]
pub struct SentApply {
    pub request_id: u64,
    pub wait_generation: u64,
    pub connection_generation: u64,
}

/// The APPLY's identity once the helper acknowledged it successfully. Every request carries a
/// token the helper echoes in its replies. Shutdown-class callers use the short IPC caps.
pub fn send_apply(
    json: &str,
    cancelled: &dyn Fn() -> bool,
    timeout_ms: i32,
    shutdown_class: bool,
) -> Option<SentApply> {
    debug!(
        "Display helper IPC: APPLY request queued (json_len={})",
        json.len()
    );
    let deadline = (timeout_ms > 0).then(|| after_ms(timeout_ms));
    let operation_cancelled = || cancelled() || is_expired(deadline);
    if operation_cancelled() {
        return None;
    }
    let wait_generation = match deadline {
        Some(deadline) => begin_apply_wait_within(deadline, &operation_cancelled),
        None => begin_apply_wait_cancellable(&operation_cancelled),
    }?;
    let request_id = NEXT_APPLY_ID.fetch_add(1, Ordering::Relaxed);
    let request = serde_json::from_str::<Value>(json).ok();
    let Some(Value::Object(mut payload)) = request.clone() else {
        error!("Display helper IPC: APPLY payload is not a JSON object.");
        return None;
    };
    payload.insert("sunshine_apply_id".into(), json!(request_id));
    if deadline.is_some() {
        payload.insert(
            "sunshine_apply_budget_ms".into(),
            json!(get_remaining_ms(deadline)),
        );
        if is_expired(deadline) {
            return None;
        }
    }
    let connect_cap = if shutdown_class {
        SHUTDOWN_IPC_TIMEOUT_MS
    } else {
        CONNECT_TIMEOUT_MS
    };
    let session = match deadline {
        Some(deadline) => get_connected_session_within(deadline, connect_cap, &operation_cancelled),
        None => get_connected_session(Some(connect_cap), &operation_cancelled),
    };
    let Some(session) = session else {
        warn!("Display helper IPC: APPLY aborted - no connection");
        return None;
    };
    let reactivation = request
        .as_ref()
        .and_then(|r| r.get("sunshine_reactivate_of"))
        .map(|owner| {
            owner.as_u64().is_some_and(|owner| {
                session.apply_acknowledged.load(Ordering::Acquire)
                    && session.configured_apply_id.load(Ordering::Acquire) == owner
            })
        });
    if reactivation == Some(false) {
        return None;
    }
    let reader_deadline = earliest(deadline, Instant::now() + APPLY_RESULT_TIMEOUT);
    let response_cancelled = || operation_cancelled() || Instant::now() >= reader_deadline;
    let reply_cancelled = || {
        response_cancelled()
            || !is_current(&session)
            || APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation
    };
    // Held through the reply; a superseded verification wait releases it in short slices
    let _reader = lock_reader(&session, reader_deadline, &reply_cancelled)?;
    if deadline.is_some() {
        payload.insert(
            "sunshine_apply_budget_ms".into(),
            json!(get_remaining_ms(deadline)),
        );
    }
    let payload = Value::Object(payload).to_string();
    let connection_generation = send_within(
        Some(&session),
        APPLY,
        payload.as_bytes(),
        &Within {
            deadline: reader_deadline,
            expected_wait: Some(wait_generation),
            timeout_cap_ms: Some(if shutdown_class {
                SHUTDOWN_IPC_TIMEOUT_MS
            } else {
                SEND_TIMEOUT_MS
            }),
            cancelled: &response_cancelled,
        },
    )?;
    if get_remaining_ms(Some(reader_deadline)) > 0
        && let Some(frame) = await_reply(
            &session,
            &Awaited {
                kind: APPLY_RESULT,
                label: Some("APPLY result"),
                id: request_id,
            },
            reader_deadline,
            &|| {
                let stop = reply_cancelled();
                if stop {
                    debug!(
                        "Display helper IPC: APPLY result wait cancelled because the connection was retired"
                    );
                }
                stop
            },
        )
    {
        if !read_apply_result(&session, &frame) {
            return None;
        }
        if reactivation.is_none() {
            session
                .configured_apply_id
                .store(request_id, Ordering::Release);
        }
        return Some(SentApply {
            request_id,
            wait_generation,
            connection_generation,
        });
    }
    if APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation {
        debug!("Display helper IPC: APPLY result wait superseded by a newer control command.");
        return None;
    }
    // The deadline that led here is spent, so the retirement gets its own budget; otherwise a
    // late reply is read as the next request's answer
    drop_connection_if_current(
        &session,
        "missing APPLY result",
        deadline.map(|_| Instant::now() + STALE_CONNECTION_RETIRE_TIMEOUT),
    );
    None
}

/// Changes only one display's refresh rate, nothing about the session or its restore state
pub fn send_refresh_rate(device_id: &str, numerator: u32, denominator: u32) -> bool {
    if device_id.is_empty() || numerator == 0 || denominator == 0 {
        return false;
    }
    let wait_generation = APPLY_WAIT_GENERATION.load(Ordering::Acquire);
    let Some(session) = get_connected_session(Some(REFRESH_RATE_CONNECT_TIMEOUT_MS), &|| false)
    else {
        warn!("Display helper IPC: refresh-rate request aborted - no connection");
        return false;
    };
    let request_id = NEXT_AUXILIARY_ID.fetch_add(1, Ordering::Relaxed);
    let deadline = Instant::now() + REFRESH_RATE_RESULT_TIMEOUT;
    let cancelled = || {
        !is_current(&session) || APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation
    };
    let Some(_reader) = lock_reader(&session, deadline, &cancelled) else {
        return false;
    };
    let mut payload = Vec::with_capacity(20 + device_id.len());
    payload.extend_from_slice(&REFRESH_RATE_V2_MAGIC.to_le_bytes());
    payload.extend_from_slice(&numerator.to_le_bytes());
    payload.extend_from_slice(&denominator.to_le_bytes());
    payload.extend_from_slice(&request_id.to_le_bytes());
    payload.extend_from_slice(device_id.as_bytes());
    if send_serialized(
        Some(&session),
        REFRESH_RATE,
        &payload,
        None,
        Some(wait_generation),
        &|| false,
    )
    .is_none()
    {
        return false;
    }
    let awaited = Awaited {
        kind: REFRESH_RATE_RESULT,
        label: None,
        id: request_id,
    };
    if let Some(frame) = await_reply(
        &session,
        &awaited,
        Instant::now() + REFRESH_RATE_RESULT_TIMEOUT,
        &cancelled,
    ) {
        return frame[1] != 0;
    }
    if cancelled() {
        debug!("Display helper IPC: refresh-rate wait superseded by a display control command.");
        return false;
    }
    drop_connection_if_current(&session, "missing refresh-rate result", None);
    false
}

/// The connection generation the REVERT went out on
pub fn send_revert(payload: &str) -> Option<u64> {
    debug!("Display helper IPC: REVERT request queued");
    let wait_generation = begin_apply_wait();
    let Some(session) = get_connected_session(None, &|| false) else {
        warn!("Display helper IPC: REVERT aborted - no connection");
        return None;
    };
    send_serialized(
        Some(&session),
        REVERT,
        payload.as_bytes(),
        None,
        Some(wait_generation),
        &|| false,
    )
}

/// Connecting and the write share the deadline
pub fn send_revert_within(payload: &str, deadline: Instant, cancelled: &dyn Fn() -> bool) -> bool {
    debug!("Display helper IPC: bounded REVERT request queued");
    let operation_cancelled = || cancelled() || Instant::now() >= deadline;
    if operation_cancelled() {
        return false;
    }
    let Some(wait_generation) = begin_apply_wait_within(deadline, &operation_cancelled) else {
        return false;
    };
    let Some(session) =
        get_connected_session_within(deadline, CONNECT_TIMEOUT_MS, &operation_cancelled)
    else {
        warn!("Display helper IPC: bounded REVERT aborted - no connection");
        return false;
    };
    send_within(
        Some(&session),
        REVERT,
        payload.as_bytes(),
        &Within {
            deadline,
            expected_wait: Some(wait_generation),
            timeout_cap_ms: Some(SEND_TIMEOUT_MS),
            cancelled: &operation_cancelled,
        },
    )
    .is_some()
}

#[repr(C)]
#[derive(Default)]
pub struct RecoveryStatus {
    pub ticket: u64,
    pub connection_generation: u64,
    /// 0 unknown, 1 active, 2 failed, 3 restored
    pub status: u8,
    pub event_revision: u64,
    pub parked: bool,
}

const RECOVERY_FAILED: u8 = 2;
const RECOVERY_RESTORED: u8 = 3;

/// The outcome of one restore ticket from the connected helper, which is never started or
/// reconnected. With park, Failed also confirms the helper parked the ticket. receive_only
/// waits for an event update without asking.
pub fn query_recovery_status(
    ticket: u64,
    connection_generation: u64,
    park: bool,
    timeout: Duration,
    receive_only: bool,
) -> Option<RecoveryStatus> {
    if ticket == 0 || timeout.is_zero() || (park && receive_only) {
        return None;
    }
    let deadline = Instant::now() + timeout;
    let session = get_cached_session_within(deadline)
        .filter(|s| connection_generation != 0 && s.generation == connection_generation)?;
    let cancelled = || !is_current(&session);
    let _reader = lock_reader(&session, deadline, &cancelled)?;
    if !receive_only {
        let mut payload = ticket.to_le_bytes().to_vec();
        payload.push(u8::from(park));
        send_within(
            Some(&session),
            RECOVERY_STATUS,
            &payload,
            &Within {
                deadline,
                expected_wait: None,
                timeout_cap_ms: Some(get_remaining_ms(Some(deadline))),
                cancelled: &cancelled,
            },
        )?;
    }
    let decode = |frame: &[u8]| RecoveryStatus {
        ticket,
        connection_generation: session.generation,
        status: frame[9],
        event_revision: read_u64(frame, 10),
        parked: frame[18] != 0,
    };
    while Instant::now() < deadline && !cancelled() {
        if let Some(frame) = take_buffered(&session, RECOVERY_STATUS_RESULT, |frame| {
            frame.len() >= 19
                && read_u64(frame, 1) == ticket
                && (!park || frame[9] != RECOVERY_FAILED || frame[18] == 1)
        }) {
            if frame[9] <= RECOVERY_RESTORED && frame[18] <= 1 {
                let status = decode(&frame);
                if !park || status.status != RECOVERY_FAILED || status.parked {
                    return Some(status);
                }
            }
            continue;
        }
        let remaining = get_remaining_ms(Some(deadline));
        if remaining <= 0 {
            break;
        }
        let frame = match session.pipe.receive(remaining.clamp(1, 100)) {
            Received::Timeout => continue,
            Received::Frame(frame) if !cancelled() => frame,
            _ => return None,
        };
        if frame[0] == RECOVERY_STATUS_RESULT {
            if frame.len() < 19 {
                continue;
            }
            let matches = read_u64(&frame, 1) == ticket;
            let parked = frame[18] == 1;
            if matches
                && frame[9] <= RECOVERY_RESTORED
                && frame[18] <= 1
                && (!park || frame[9] != RECOVERY_FAILED || parked)
            {
                return Some(decode(&frame));
            }
            // A delayed read-only reply doesn't prove the helper parked the ticket
            if matches && frame[9] == RECOVERY_FAILED && park && !parked {
                continue;
            }
            buffer_response(&session, &frame);
            continue;
        }
        if frame[0] == PING {
            continue;
        }
        if is_bufferable(frame[0]) {
            buffer_response(&session, &frame);
        }
    }
    None
}

fn send_simple(kind: u8, label: &str, payload: &[u8], begin_wait: bool) -> bool {
    debug!("Display helper IPC: {label} request queued");
    let wait_generation = if begin_wait {
        begin_apply_wait()
    } else {
        APPLY_WAIT_GENERATION.load(Ordering::Acquire)
    };
    let Some(session) = get_connected_session(None, &|| false) else {
        warn!("Display helper IPC: {label} aborted - no connection");
        return false;
    };
    send_serialized(
        Some(&session),
        kind,
        payload,
        None,
        Some(wait_generation),
        &|| false,
    )
    .is_some()
}

pub fn send_export_golden(payload: &str) -> bool {
    send_simple(EXPORT_GOLDEN, "EXPORT_GOLDEN", payload.as_bytes(), false)
}

pub fn send_reset() -> bool {
    send_simple(RESET, "RESET", &[], true)
}

pub fn send_snapshot_current(payload: &str) -> bool {
    send_simple(
        SNAPSHOT_CURRENT,
        "SNAPSHOT_CURRENT",
        payload.as_bytes(),
        false,
    )
}

/// Stream-start DISARM is authoritative: an earlier restore must not keep racing the next
/// session's virtual display setup. Uses only the cached connection.
pub fn send_disarm_fast(timeout_ms: i32, deadline: Deadline) -> bool {
    debug!("Display helper IPC: DISARM (fast) request queued (timeout_ms={timeout_ms})");
    if timeout_ms <= 0 {
        return false;
    }
    let deadline = earliest(deadline, after_ms(timeout_ms));
    let Some(wait_generation) = begin_apply_wait_within(deadline, &|| false) else {
        return false;
    };
    let session = get_cached_session_within(deadline);
    send_within(
        session.as_ref(),
        DISARM,
        &[1],
        &Within {
            expected_wait: Some(wait_generation),
            ..Within::new(deadline)
        },
    )
    .is_some()
}

/// The long-standing snapshot payload is a bare exclusion array; the request token goes in an
/// object the helper tells apart from metadata-only requests
fn add_snapshot_id(payload: &str, request_id: u64) -> Option<String> {
    let mut value = serde_json::from_str::<Value>(if payload.is_empty() { "{}" } else { payload })
        .unwrap_or(Value::Null);
    if value.is_array() {
        value = json!({ "exclude_devices": value });
    }
    let Value::Object(object) = &mut value else {
        error!(
            "Display helper IPC: SNAPSHOT_CURRENT payload must be a JSON object or exclusion array."
        );
        return None;
    };
    object.insert("sunshine_snapshot_id".into(), json!(request_id));
    Some(value.to_string())
}

fn await_snapshot(
    session: &Session,
    request_id: u64,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Option<bool> {
    if request_id == 0 || get_remaining_ms(Some(deadline)) <= 0 {
        return None;
    }
    let frame = await_reply(
        session,
        &Awaited {
            kind: SNAPSHOT_RESULT,
            label: Some("SNAPSHOT_CURRENT result"),
            id: request_id,
        },
        deadline,
        cancelled,
    )?;
    Some(frame[1] != 0)
}

/// Saves the current display state and waits for the helper's result
pub fn send_snapshot_current_and_wait(payload: &str, timeout_ms: i32) -> bool {
    debug!("Display helper IPC: SNAPSHOT_CURRENT request queued with completion wait");
    if timeout_ms <= 0 {
        return false;
    }
    let wait_generation = APPLY_WAIT_GENERATION.load(Ordering::Acquire);
    let Some(session) = get_connected_session(None, &|| false)
        .filter(|s| s.apply_acknowledged.load(Ordering::Acquire))
    else {
        warn!(
            "Display helper IPC: SNAPSHOT_CURRENT completion wait requires an acknowledged APPLY."
        );
        return false;
    };
    let request_id = NEXT_AUXILIARY_ID.fetch_add(1, Ordering::Relaxed);
    let deadline = after_ms(timeout_ms);
    let cancelled = || {
        !is_current(&session) || APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation
    };
    let Some(_reader) = lock_reader(&session, deadline, &cancelled) else {
        return false;
    };
    let Some(payload) = add_snapshot_id(payload, request_id) else {
        return false;
    };
    if send_serialized(
        Some(&session),
        SNAPSHOT_CURRENT,
        payload.as_bytes(),
        None,
        Some(wait_generation),
        &|| false,
    )
    .is_none()
    {
        return false;
    }
    if let Some(result) = await_snapshot(&session, request_id, deadline, &cancelled) {
        return result;
    }
    if cancelled() {
        debug!("Display helper IPC: snapshot wait superseded by a display control command.");
        return false;
    }
    drop_connection_if_current(&session, "missing SNAPSHOT_CURRENT result", None);
    false
}

/// Connecting, the write and the result share the deadline, capped like an unbounded snapshot
/// so a slow one can't starve the APPLY after it. Dispatch-only before the first acknowledged
/// APPLY.
pub fn send_snapshot_current_within(
    payload: &str,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    debug!("Display helper IPC: bounded SNAPSHOT_CURRENT request queued");
    let stage_deadline = deadline.min(Instant::now() + SNAPSHOT_RESULT_TIMEOUT);
    let operation_cancelled = || cancelled() || Instant::now() >= stage_deadline;
    if operation_cancelled() {
        return false;
    }
    let wait_generation = APPLY_WAIT_GENERATION.load(Ordering::Acquire);
    let Some(session) =
        get_connected_session_within(stage_deadline, CONNECT_TIMEOUT_MS, &operation_cancelled)
    else {
        warn!("Display helper IPC: bounded SNAPSHOT_CURRENT aborted - no connection");
        return false;
    };
    let superseded = || {
        cancelled()
            || !is_current(&session)
            || APPLY_WAIT_GENERATION.load(Ordering::Acquire) != wait_generation
    };
    let reply_cancelled = || operation_cancelled() || superseded();
    let request_id = session
        .apply_acknowledged
        .load(Ordering::Acquire)
        .then(|| NEXT_AUXILIARY_ID.fetch_add(1, Ordering::Relaxed));
    let payload = match request_id {
        Some(id) => match add_snapshot_id(payload, id) {
            Some(payload) => payload,
            None => return false,
        },
        None => payload.to_owned(),
    };
    let _reader = match request_id {
        Some(_) => match lock_reader(&session, stage_deadline, &reply_cancelled) {
            Some(reader) => Some(reader),
            None => return false,
        },
        None => None,
    };
    if send_within(
        Some(&session),
        SNAPSHOT_CURRENT,
        payload.as_bytes(),
        &Within {
            deadline: stage_deadline,
            expected_wait: Some(wait_generation),
            timeout_cap_ms: Some(SEND_TIMEOUT_MS),
            cancelled: &reply_cancelled,
        },
    )
    .is_none()
    {
        return false;
    }
    let Some(request_id) = request_id else {
        return true;
    };
    if let Some(result) = await_snapshot(&session, request_id, stage_deadline, &reply_cancelled) {
        return result;
    }
    // Running out of budget is the normal way here and must still retire the pipe
    if !superseded() {
        drop_connection_if_current(
            &session,
            "missing bounded SNAPSHOT_CURRENT result",
            Some(Instant::now() + STALE_CONNECTION_RETIRE_TIMEOUT),
        );
    }
    false
}

pub fn send_ping() -> bool {
    let session = get_connected_session(None, &|| false);
    send_serialized(session.as_ref(), PING, &[], None, None, &|| false).is_some()
}

/// Connecting and the write are bounded by the timeout
pub fn send_ping_cancellable(
    timeout_ms: i32,
    cancelled: &dyn Fn() -> bool,
    deadline: Deadline,
) -> bool {
    if timeout_ms <= 0 || cancelled() {
        return false;
    }
    let deadline = earliest(deadline, after_ms(timeout_ms));
    let session = get_connected_session_within(deadline, timeout_ms, cancelled);
    send_within(
        session.as_ref(),
        PING,
        &[],
        &Within {
            deadline,
            expected_wait: None,
            timeout_cap_ms: Some(timeout_ms),
            cancelled,
        },
    )
    .is_some()
}

/// Uses only the cached connection
pub fn send_ping_fast(timeout_ms: i32, deadline: Deadline) -> bool {
    if timeout_ms <= 0 {
        return false;
    }
    let deadline = earliest(deadline, after_ms(timeout_ms));
    let session = get_cached_session_within(deadline);
    send_within(session.as_ref(), PING, &[], &Within::new(deadline)).is_some()
}

/// The decoded reply of the exact request from the helper process at the pipe's other end
fn exchange_borrow(
    command: u8,
    reply_kind: u8,
    payload: &[u8],
    request: Request,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    attempted: &mut bool,
) -> Option<BorrowResult> {
    *attempted = false;
    let session = get_connected_session_within(deadline, CONNECT_TIMEOUT_MS, cancelled)?;
    let stopped = || !is_current(&session) || cancelled();
    let _reader = lock_reader(&session, deadline, &stopped)?;
    send_serialized_within(
        Some(&session),
        command,
        payload,
        &Within {
            deadline,
            expected_wait: None,
            timeout_cap_ms: Some(get_remaining_ms(Some(deadline))),
            cancelled: &stopped,
        },
        attempted,
    )?;
    let decode = |frame: &[u8]| {
        if frame.first() != Some(&reply_kind) {
            return None;
        }
        let result = decode_result(&frame[1..])?;
        (result.token.request == request
            && session.pipe.get_peer_process_id() == Some(result.token.helper.pid))
        .then_some(result)
    };
    while Instant::now() < deadline && !stopped() {
        if let Some(frame) = take_buffered(&session, reply_kind, |frame| decode(frame).is_some()) {
            return decode(&frame);
        }
        let frame = match session
            .pipe
            .receive(get_remaining_ms(Some(deadline)).clamp(1, 100))
        {
            Received::Timeout => continue,
            Received::Frame(frame) if !stopped() => frame,
            _ => return None,
        };
        if let Some(result) = decode(&frame) {
            return Some(result);
        }
        buffer_response(&session, &frame);
    }
    None
}

pub fn release_borrow(token: Token, deadline: Instant) -> bool {
    let result = exchange_borrow(
        BORROW_RELEASE,
        BORROW_RELEASE_RESULT,
        &encode_release(token),
        token.request,
        deadline,
        &|| false,
        &mut false,
    );
    let cancellation = !token.helper.is_valid() && token.connection_epoch == 0;
    result.is_some_and(|r| r.success && (cancellation || r.token == token))
}

/// The helper's quiescence; completion_unknown when a cancelled acquire's retirement wasn't
/// acknowledged, since it could still park a later transaction
pub fn acquire_borrow(
    request: Request,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    completion_unknown: &mut bool,
) -> Option<BorrowResult> {
    *completion_unknown = false;
    if !request.is_valid() || cancelled() || Instant::now() >= deadline {
        return None;
    }
    let mut attempted = false;
    let result = exchange_borrow(
        BORROW_ACQUIRE,
        BORROW_ACQUIRE_RESULT,
        &encode_acquire(request),
        request,
        deadline,
        cancelled,
        &mut attempted,
    );
    if let Some(result) = result
        && result.success
        && !cancelled()
    {
        return Some(result);
    }
    if !attempted || result.is_some_and(|r| !r.success) {
        return None;
    }
    let cancel = result.map_or(
        Token {
            request,
            ..Default::default()
        },
        |r| r.token,
    );
    *completion_unknown = !release_borrow(cancel, Instant::now() + Duration::from_millis(500));
    None
}
