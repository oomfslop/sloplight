//! The server's display borrow: it inhibits every native display mutation of the helper while it
//! holds the machine-wide mutation mutex

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use display::protocol::{
    BORROW_ACQUIRE, BORROW_ACQUIRE_RESULT, BORROW_RELEASE, BORROW_RELEASE_RESULT, BorrowResult,
    GATE, GateScope, ProcessContext, Request, Token, decode_acquire, decode_release, encode_result,
    get_current_context, is_controller_alive, open_mutation_mutex,
};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{ReleaseMutex, WaitForSingleObject};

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
    let mutex = open_mutation_mutex(get_current_context())?;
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
            BORROW_ACQUIRE => decode_acquire(payload)
                .filter(|request| peer_pid == Some(request.controller.pid))
                .map(Command::Acquire),
            BORROW_RELEASE => decode_release(payload)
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
                        BORROW_ACQUIRE_RESULT,
                        encode_result(BorrowResult {
                            token,
                            success,
                            keepalive,
                        }),
                        *epoch,
                    );
                }
                Command::Release(token) => {
                    let (token, success) = self.release(token, *epoch);
                    reply(
                        BORROW_RELEASE_RESULT,
                        encode_result(BorrowResult {
                            token,
                            success,
                            keepalive: 0,
                        }),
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
