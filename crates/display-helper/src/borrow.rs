//! The server's display borrow: it inhibits every native display mutation of the helper while it
//! holds the machine-wide mutation mutex

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_ABANDONED,
    WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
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
    OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ReleaseMutex,
    WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR, w};

pub const ACQUIRE_MESSAGE: u8 = 17;
pub const ACQUIRE_RESULT_MESSAGE: u8 = 18;
pub const RELEASE_MESSAGE: u8 = 19;
pub const RELEASE_RESULT_MESSAGE: u8 = 20;
const PROTOCOL_VERSION: u64 = 1;

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct ProcessContext {
    pub pid: u32,
    pub creation_time: u64,
}

impl ProcessContext {
    fn is_valid(self) -> bool {
        self.pid != 0 && self.creation_time != 0
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Request {
    pub controller: ProcessContext,
    pub id: u64,
}

impl Request {
    fn is_valid(self) -> bool {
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
    fn is_valid(self) -> bool {
        self.request.is_valid() && self.helper.is_valid() && self.connection_epoch != 0
    }
}

fn read_le(bytes: &[u8], offset: usize, count: usize) -> u64 {
    (0..count).fold(0, |value, n| {
        value | (u64::from(bytes[offset + n]) << (n * 8))
    })
}

fn decode_request_prefix(bytes: &[u8]) -> Option<Request> {
    if bytes.len() < 24 || read_le(bytes, 0, 4) != PROTOCOL_VERSION {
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

fn decode_acquire(bytes: &[u8]) -> Option<Request> {
    if bytes.len() == 24 {
        decode_request_prefix(bytes)
    } else {
        None
    }
}

fn decode_release(bytes: &[u8]) -> Option<Token> {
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

pub fn encode_result(token: Token, success: bool, keepalive: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(53);
    bytes.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes());
    bytes.extend_from_slice(&token.request.controller.pid.to_le_bytes());
    bytes.extend_from_slice(&token.request.controller.creation_time.to_le_bytes());
    bytes.extend_from_slice(&token.request.id.to_le_bytes());
    bytes.extend_from_slice(&token.helper.pid.to_le_bytes());
    bytes.extend_from_slice(&token.helper.creation_time.to_le_bytes());
    bytes.extend_from_slice(&token.connection_epoch.to_le_bytes());
    bytes.extend_from_slice(&keepalive.to_le_bytes());
    bytes.push(u8::from(success));
    bytes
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

pub static GATE: std::sync::LazyLock<Gate> = std::sync::LazyLock::new(Gate::default);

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

    fn acquire(&self, request: Request, deadline: Instant, cancelled: &dyn Fn() -> bool) -> bool {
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

    fn release(&self, request: Request) {
        let mut state = self.state.lock().unwrap();
        // A late acquire can't resurrect a cancelled request
        state.retire(request);
        state.held.remove(&request);
        self.changed.notify_all();
    }

    pub fn is_inhibited(&self) -> bool {
        self.state.lock().unwrap().is_inhibited()
    }
}

fn get_process_context(process: HANDLE, pid: u32) -> Option<ProcessContext> {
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
fn is_controller_alive(context: ProcessContext) -> Option<bool> {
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

/// The machine-wide mutation mutex, accessible to SYSTEM, Administrators and our user. Never
/// falls back to another object, which would bypass a live borrow.
fn open_mutation_mutex() -> Option<HANDLE> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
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
    let sddl = display::api::to_wide(&sddl);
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

thread_local! {
    static NATIVE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The process gate plus the mutation mutex a borrowing server retains
pub struct NativeScope {
    _local: GateScope,
    mutex: HANDLE,
}

impl Drop for NativeScope {
    fn drop(&mut self) {
        NATIVE_DEPTH.set(NATIVE_DEPTH.get() - 1);
        let _ = unsafe { ReleaseMutex(self.mutex) };
        let _ = unsafe { CloseHandle(self.mutex) };
    }
}

pub fn enter_native_scope(wait: bool, cancelled: &dyn Fn() -> bool) -> Option<NativeScope> {
    let nested = NATIVE_DEPTH.get() != 0;
    let local = GATE.enter(wait, cancelled)?;
    let mutex = open_mutation_mutex()?;
    loop {
        let status = unsafe { WaitForSingleObject(mutex, 25) };
        if status == WAIT_OBJECT_0 || status == WAIT_ABANDONED {
            NATIVE_DEPTH.set(NATIVE_DEPTH.get() + 1);
            return Some(NativeScope {
                _local: local,
                mutex,
            });
        }
        if status != WAIT_TIMEOUT || cancelled() || (!nested && (!wait || GATE.is_inhibited())) {
            let _ = unsafe { CloseHandle(mutex) };
            return None;
        }
    }
}

enum Command {
    Acquire(Request),
    Release(Token),
}

/// Borrow requests from the pipe, serviced by the main loop between display operations
pub struct Mailbox {
    queue: Mutex<VecDeque<(Command, u64)>>,
    tokens: Mutex<BTreeMap<Request, Token>>,
    helper: ProcessContext,
}

impl Mailbox {
    pub fn new() -> Self {
        Self {
            queue: Mutex::default(),
            tokens: Mutex::default(),
            helper: get_current_context(),
        }
    }

    /// False unless this is a well-formed borrow message from the controller itself
    pub fn post(&self, kind: u8, payload: &[u8], epoch: u64, peer_pid: Option<u32>) -> bool {
        if epoch == 0 {
            return false;
        }
        let command = match kind {
            ACQUIRE_MESSAGE => decode_acquire(payload)
                .filter(|request| peer_pid == Some(request.controller.pid))
                .map(Command::Acquire),
            RELEASE_MESSAGE => decode_release(payload)
                .filter(|token| peer_pid == Some(token.request.controller.pid))
                .map(Command::Release),
            _ => None,
        };
        let Some(command) = command else {
            return false;
        };
        self.queue.lock().unwrap().push_back((command, epoch));
        true
    }

    /// The keepalive handle is the SudoVDA control handle, which the helper never opens
    fn acquire(&self, request: Request, epoch: u64) -> (Token, bool, u64) {
        let token = Token {
            request,
            helper: self.helper,
            connection_epoch: epoch,
        };
        if !self.helper.is_valid()
            || epoch == 0
            || is_controller_alive(request.controller) != Some(true)
        {
            return (token, false, 0);
        }
        let mut tokens = self.tokens.lock().unwrap();
        // A retransmission keeps the original token
        let token = match tokens.get(&request) {
            Some(existing) => *existing,
            None => {
                let deadline = Instant::now() + Duration::from_secs(1);
                if !GATE.acquire(request, deadline, &|| {
                    is_controller_alive(request.controller) != Some(true)
                }) {
                    return (token, false, 0);
                }
                tokens.insert(request, token);
                token
            }
        };
        (token, true, 0)
    }

    fn release(&self, token: Token, epoch: u64) -> (Token, bool) {
        let mut tokens = self.tokens.lock().unwrap();
        let existing = tokens.get(&token.request).copied();
        if !token.helper.is_valid() && token.connection_epoch == 0 {
            // Cancellations only apply on their originating pipe
            if existing.is_some_and(|e| e.connection_epoch != epoch) {
                return (token, false);
            }
            GATE.release(token.request);
            tokens.remove(&token.request);
            let token = existing.unwrap_or(Token {
                request: token.request,
                helper: self.helper,
                connection_epoch: epoch,
            });
            return (token, true);
        }
        if token.helper != self.helper || existing != Some(token) {
            return (token, false);
        }
        GATE.release(token.request);
        tokens.remove(&token.request);
        (token, true)
    }

    /// Handles one queued command and drops borrows of dead controllers
    pub fn service(&self, reply: &dyn Fn(u8, Vec<u8>, u64)) -> bool {
        let command = self.queue.lock().unwrap().pop_front();
        if let Some((command, epoch)) = &command {
            match *command {
                Command::Acquire(request) => {
                    let (token, success, keepalive) = self.acquire(request, *epoch);
                    reply(
                        ACQUIRE_RESULT_MESSAGE,
                        encode_result(token, success, keepalive),
                        *epoch,
                    );
                }
                Command::Release(token) => {
                    let (token, success) = self.release(token, *epoch);
                    reply(
                        RELEASE_RESULT_MESSAGE,
                        encode_result(token, success, 0),
                        *epoch,
                    );
                }
            }
        }
        // Uncertain liveness keeps the borrow
        self.tokens.lock().unwrap().retain(|request, _| {
            let dead = is_controller_alive(request.controller) == Some(false);
            if dead {
                GATE.release(*request);
            }
            !dead
        });
        command.is_some()
    }

    pub fn is_inhibited(&self) -> bool {
        GATE.is_inhibited()
    }
}
