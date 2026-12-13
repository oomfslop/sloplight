//! The server's private control pipe to the display helper: message kinds, framing and the
//! display borrow, which inhibits every display mutation of both processes while the server
//! holds it

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_FAILED,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::api::to_wide;

pub const APPLY: u8 = 1;
pub const REVERT: u8 = 2;
pub const RESET: u8 = 3;
pub const EXPORT_GOLDEN: u8 = 4;
pub const LOG_LEVEL: u8 = 5;
pub const APPLY_RESULT: u8 = 6;
pub const DISARM: u8 = 7;
pub const SNAPSHOT_CURRENT: u8 = 8;
pub const VERIFICATION_RESULT: u8 = 9;
pub const REFRESH_RATE: u8 = 10;
pub const REFRESH_RATE_RESULT: u8 = 11;
pub const SNAPSHOT_RESULT: u8 = 12;
pub const RECOVERY_STATUS: u8 = 15;
pub const RECOVERY_STATUS_RESULT: u8 = 16;
pub const BORROW_ACQUIRE: u8 = 17;
pub const BORROW_ACQUIRE_RESULT: u8 = 18;
pub const BORROW_RELEASE: u8 = 19;
pub const BORROW_RELEASE_RESULT: u8 = 20;
pub const PING: u8 = 0xfe;
pub const STOP: u8 = 0xff;
/// "SFR2", the correlated refresh rate request
pub const REFRESH_RATE_V2_MAGIC: u32 = 0x3252_4653;
/// Frames are a little-endian u32 length and the message
pub const MAX_FRAME: usize = 2 << 20;

const BORROW_PROTOCOL_VERSION: u64 = 1;

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct ProcessContext {
    pub pid: u32,
    pub creation_time: u64,
}

impl ProcessContext {
    pub fn is_valid(self) -> bool {
        self.pid != 0 && self.creation_time != 0
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Request {
    pub controller: ProcessContext,
    pub id: u64,
}

impl Request {
    pub fn is_valid(self) -> bool {
        self.controller.is_valid() && self.id != 0
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Token {
    pub request: Request,
    pub helper: ProcessContext,
    pub connection_epoch: u64,
}

impl Token {
    pub fn is_valid(self) -> bool {
        self.request.is_valid() && self.helper.is_valid() && self.connection_epoch != 0
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct BorrowResult {
    pub token: Token,
    pub success: bool,
    /// Meaningful only inside the helper: duplicate it before use
    pub keepalive: u64,
}

fn read_le(bytes: &[u8], offset: usize, count: usize) -> u64 {
    (0..count).fold(0, |value, n| {
        value | (u64::from(bytes[offset + n]) << (n * 8))
    })
}

fn decode_request_prefix(bytes: &[u8]) -> Option<Request> {
    if bytes.len() < 24 || read_le(bytes, 0, 4) != BORROW_PROTOCOL_VERSION {
        return None;
    }
    let request = Request {
        controller: ProcessContext {
            pid: read_le(bytes, 4, 4) as u32,
            creation_time: read_le(bytes, 8, 8),
        },
        id: read_le(bytes, 16, 8),
    };
    request.is_valid().then_some(request)
}

pub fn encode_acquire(request: Request) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(53);
    bytes.extend_from_slice(&(BORROW_PROTOCOL_VERSION as u32).to_le_bytes());
    bytes.extend_from_slice(&request.controller.pid.to_le_bytes());
    bytes.extend_from_slice(&request.controller.creation_time.to_le_bytes());
    bytes.extend_from_slice(&request.id.to_le_bytes());
    bytes
}

pub fn decode_acquire(bytes: &[u8]) -> Option<Request> {
    if bytes.len() == 24 {
        decode_request_prefix(bytes)
    } else {
        None
    }
}

pub fn encode_release(token: Token) -> Vec<u8> {
    let mut bytes = encode_acquire(token.request);
    bytes.extend_from_slice(&token.helper.pid.to_le_bytes());
    bytes.extend_from_slice(&token.helper.creation_time.to_le_bytes());
    bytes.extend_from_slice(&token.connection_epoch.to_le_bytes());
    bytes
}

pub fn decode_release(bytes: &[u8]) -> Option<Token> {
    let request = decode_request_prefix(bytes)?;
    if bytes.len() != 44 {
        return None;
    }
    let token = Token {
        request,
        helper: ProcessContext {
            pid: read_le(bytes, 24, 4) as u32,
            creation_time: read_le(bytes, 28, 8),
        },
        connection_epoch: read_le(bytes, 36, 8),
    };
    // A zero helper and epoch cancels exactly an unacknowledged acquire
    let cancellation = token.helper == ProcessContext::default() && token.connection_epoch == 0;
    (token.is_valid() || cancellation).then_some(token)
}

pub fn encode_result(result: BorrowResult) -> Vec<u8> {
    let mut bytes = encode_release(result.token);
    bytes.extend_from_slice(&result.keepalive.to_le_bytes());
    bytes.push(u8::from(result.success));
    bytes
}

pub fn decode_result(bytes: &[u8]) -> Option<BorrowResult> {
    if bytes.len() != 53 || bytes[52] > 1 {
        return None;
    }
    let token = decode_release(&bytes[..44]).filter(|t| t.is_valid())?;
    Some(BorrowResult {
        token,
        success: bytes[52] != 0,
        keepalive: read_le(bytes, 44, 8),
    })
}

#[derive(Default)]
struct GateState {
    held: BTreeSet<Request>,
    retired: BTreeMap<ProcessContext, u64>,
    depth: HashMap<u64, usize>,
    active: usize,
    permanent: bool,
}

impl GateState {
    fn is_inhibited(&self) -> bool {
        self.permanent || !self.held.is_empty()
    }

    fn retire(&mut self, request: Request) {
        let retired = self.retired.entry(request.controller).or_default();
        *retired = (*retired).max(request.id);
    }
}

/// Admission of display mutations: reentrant per thread, closed while any borrow is held
#[derive(Default)]
pub struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

pub static GATE: LazyLock<Gate> = LazyLock::new(Gate::default);

fn get_thread_token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TOKEN.with(|token| *token)
}

pub struct GateScope(u64);

impl Drop for GateScope {
    fn drop(&mut self) {
        let mut state = GATE.state.lock().unwrap();
        if let Some(depth) = state.depth.get_mut(&self.0) {
            *depth -= 1;
            if *depth == 0 {
                state.depth.remove(&self.0);
                state.active -= 1;
                GATE.changed.notify_all();
            }
        }
    }
}

impl Gate {
    pub fn enter(&self, wait: bool, cancelled: &dyn Fn() -> bool) -> Option<GateScope> {
        let thread = get_thread_token();
        let mut state = self.state.lock().unwrap();
        if let Some(depth) = state.depth.get_mut(&thread) {
            *depth += 1;
            return Some(GateScope(thread));
        }
        while state.is_inhibited() {
            if !wait || cancelled() {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        if wait && cancelled() {
            return None;
        }
        state.depth.insert(thread, 1);
        state.active += 1;
        Some(GateScope(thread))
    }

    /// Closes admission and waits for the scopes inside to leave
    pub fn acquire(
        &self,
        request: Request,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        if !request.is_valid() {
            return false;
        }
        let mut state = self.state.lock().unwrap();
        if state.permanent
            || state
                .retired
                .get(&request.controller)
                .is_some_and(|&id| request.id <= id)
        {
            return false;
        }
        state.held.insert(request);
        self.changed.notify_all();
        loop {
            if cancelled() || Instant::now() >= deadline {
                state.held.remove(&request);
                state.retire(request);
                self.changed.notify_all();
                return false;
            }
            if state.active == 0 {
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }

    pub fn release(&self, request: Request) {
        let mut state = self.state.lock().unwrap();
        // A late acquire can't resurrect a cancelled request
        state.retire(request);
        state.held.remove(&request);
        self.changed.notify_all();
    }

    pub fn is_inhibited(&self) -> bool {
        self.state.lock().unwrap().is_inhibited()
    }

    pub fn is_permanently_inhibited(&self) -> bool {
        self.state.lock().unwrap().permanent
    }

    /// An unknown borrow outcome keeps admission closed for the process' lifetime
    pub fn retain_unknown(&self) {
        self.state.lock().unwrap().permanent = true;
        self.changed.notify_all();
    }
}

pub fn get_process_context(process: HANDLE, pid: u32) -> Option<ProcessContext> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some(ProcessContext {
        pid,
        creation_time: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
    })
}

pub fn get_current_context() -> ProcessContext {
    get_process_context(unsafe { GetCurrentProcess() }, unsafe {
        GetCurrentProcessId()
    })
    .unwrap_or_default()
}

/// None when liveness can't be determined
pub fn is_controller_alive(context: ProcessContext) -> Option<bool> {
    if !context.is_valid() {
        return Some(false);
    }
    let Ok(process) = (unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            context.pid,
        )
    }) else {
        return (unsafe { GetLastError() } == ERROR_INVALID_PARAMETER).then_some(false);
    };
    let actual = get_process_context(process, context.pid);
    let status = unsafe { WaitForSingleObject(process, 0) };
    let _ = unsafe { CloseHandle(process) };
    if status == WAIT_FAILED {
        return None;
    }
    Some(actual? == context && status == WAIT_TIMEOUT)
}

/// The machine-wide mutation mutex, accessible to SYSTEM, Administrators and the helper's user.
/// Never falls back to another object, which would bypass a live borrow.
pub fn open_mutation_mutex(helper: ProcessContext) -> Option<HANDLE> {
    let own = helper.pid == unsafe { GetCurrentProcessId() };
    let process = if own {
        unsafe { GetCurrentProcess() }
    } else {
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, helper.pid) }.ok()?
    };
    let mut token = HANDLE::default();
    let opened = get_process_context(process, helper.pid) == Some(helper)
        && unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.is_ok();
    if !own {
        let _ = unsafe { CloseHandle(process) };
    }
    if !opened {
        return None;
    }
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
    let mut user = vec![0u64; (size as usize).div_ceil(8)];
    let queried = size != 0
        && unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(user.as_mut_ptr().cast()),
                size,
                &mut size,
            )
        }
        .is_ok();
    let _ = unsafe { CloseHandle(token) };
    if !queried {
        return None;
    }
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) }
        .ok()?;
    let sddl = format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{})",
        unsafe { sid.to_string() }.unwrap_or_default()
    );
    unsafe { LocalFree(Some(HLOCAL(sid.0.cast()))) };
    let sddl = to_wide(&sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .ok()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let mutex = unsafe {
        CreateMutexW(
            Some(&attributes),
            false,
            w!(r"Global\SunshineDisplayHelperMutationV1"),
        )
    };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    mutex.ok()
}
