//! Borrowing the display helper while capture reads an existing exact target: the helper's
//! quiescence, its mutation mutex and the driver handles stay held until the borrow is released

use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use display::protocol::{
    BorrowResult, GATE, ProcessContext, Request, Token, get_current_context, get_process_context,
    is_controller_alive, open_mutation_mutex,
};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    ReleaseMutex, WaitForSingleObject,
};

use crate::{dhclient, sudovda, sunshine_vd, vdcontrol, win};

/// Set at exit: late borrows keep their native holds until the process dies instead of
/// touching torn down state
static TEARDOWN: AtomicBool = AtomicBool::new(false);

fn register_teardown_guard() -> bool {
    static REGISTERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> i32;
    }
    extern "C" fn started() {
        TEARDOWN.store(true, Ordering::Release);
    }
    *REGISTERED.get_or_init(|| unsafe { atexit(started) } == 0)
}

#[derive(Default)]
struct KernelState {
    finished: bool,
    acquired: bool,
    uncertain: bool,
    release: bool,
}

/// The helper's mutation mutex, owned by a thread of its own since Windows mutexes belong to
/// threads while borrows move between them
struct KernelHold {
    state: Arc<(Mutex<KernelState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl KernelHold {
    /// uncertain when a helper worker abandoned the mutex inside native work
    fn acquire(helper: ProcessContext, deadline: Instant, uncertain: &mut bool) -> Option<Self> {
        let state = Arc::new((Mutex::new(KernelState::default()), Condvar::new()));
        let shared = state.clone();
        let worker = std::thread::spawn(move || {
            let (lock, changed) = &*shared;
            let mutex = open_mutation_mutex(helper);
            let (mut acquired, mut uncertain) = (false, false);
            if let Some(mutex) = mutex {
                while Instant::now() < deadline && !lock.lock().unwrap().release {
                    let status = unsafe { WaitForSingleObject(mutex, 25) };
                    if status == WAIT_OBJECT_0 {
                        acquired = true;
                        break;
                    }
                    if status == WAIT_ABANDONED {
                        uncertain = true;
                        let _ = unsafe { ReleaseMutex(mutex) };
                        break;
                    }
                    if status != WAIT_TIMEOUT {
                        break;
                    }
                }
            }
            let mut state = lock.lock().unwrap();
            state.acquired = acquired;
            state.uncertain = uncertain;
            state.finished = true;
            changed.notify_all();
            if acquired {
                state = changed.wait_while(state, |s| !s.release).unwrap();
            }
            drop(state);
            if let Some(mutex) = mutex {
                if acquired {
                    let _ = unsafe { ReleaseMutex(mutex) };
                }
                let _ = unsafe { CloseHandle(mutex) };
            }
        });
        let mut hold = Self {
            state,
            worker: Some(worker),
        };
        let shared = hold.state.clone();
        let (lock, changed) = &*shared;
        let mut state = lock.lock().unwrap();
        while !state.finished {
            if Instant::now() >= deadline {
                state.release = true;
                changed.notify_all();
                drop(state);
                hold.join();
                *uncertain = lock.lock().unwrap().uncertain;
                return None;
            }
            state = changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        *uncertain = state.uncertain;
        let acquired = state.acquired;
        drop(state);
        acquired.then_some(hold)
    }

    fn join(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for KernelHold {
    fn drop(&mut self) {
        let (lock, changed) = &*self.state;
        lock.lock().unwrap().release = true;
        changed.notify_all();
        self.join();
    }
}

/// The driver handles a borrowed helper may be relying on, and its own keepalive
struct Resources {
    _transport: Option<Arc<vdcontrol::Transport>>,
    _handles: Vec<OwnedHandle>,
}

fn pin_resources(reply: &BorrowResult) -> Option<Resources> {
    let transport = sunshine_vd::retain_transport();
    let mut handles: Vec<OwnedHandle> = sudovda::duplicate_handle().ok()?.into_iter().collect();
    if reply.keepalive != 0 {
        let source = usize::try_from(reply.keepalive).ok()?;
        let helper = win::own(
            unsafe {
                OpenProcess(
                    PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    reply.token.helper.pid,
                )
            }
            .ok()?,
        );
        if get_process_context(win::borrow(&helper), reply.token.helper.pid)
            != Some(reply.token.helper)
        {
            return None;
        }
        let mut duplicate = HANDLE::default();
        unsafe {
            DuplicateHandle(
                win::borrow(&helper),
                HANDLE(source as *mut _),
                GetCurrentProcess(),
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .ok()?;
        if duplicate.is_invalid() || duplicate.0.is_null() {
            return None;
        }
        handles.push(win::own(duplicate));
    }
    Some(Resources {
        _transport: transport,
        _handles: handles,
    })
}

/// Keeps native holds whose release wasn't confirmed for the process' lifetime
fn retain_unknown(kernel: Option<KernelHold>, resources: Option<Resources>) {
    std::mem::forget(kernel);
    std::mem::forget(resources);
}

pub struct Hold {
    request: Request,
    token: Token,
    kernel: Mutex<Option<KernelHold>>,
    resources: Mutex<Option<Resources>>,
    fence_unknown: extern "C" fn(),
}

impl Hold {
    fn fence(&self) {
        GATE.retain_unknown();
        (self.fence_unknown)();
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let kernel = self.kernel.get_mut().unwrap().take();
        let resources = self.resources.get_mut().unwrap().take();
        if TEARDOWN.load(Ordering::Acquire) {
            // The request stays inhibited; nothing else may be touched now
            retain_unknown(kernel, resources);
            return;
        }
        if !dhclient::release_borrow(self.token, Instant::now() + Duration::from_millis(750)) {
            self.fence();
            retain_unknown(kernel, resources);
            return;
        }
        // Writes reopen only after the resources and the kernel hold are gone
        drop(resources);
        drop(kernel);
        GATE.release(self.request);
    }
}

static CURRENT: Mutex<Weak<Hold>> = Mutex::new(Weak::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn fence_unknown(fence: extern "C" fn()) {
    GATE.retain_unknown();
    fence();
}

/// Borrows the helper, or reuses the live borrow, and observes the target under it; the borrow
/// lasts until the returned hold is dropped. fence closes the target leases for good.
pub fn observe(observe: &mut dyn FnMut() -> bool, fence: extern "C" fn()) -> Option<Arc<Hold>> {
    if TEARDOWN.load(Ordering::Acquire) {
        return None;
    }
    let mut current = CURRENT.lock().unwrap();
    if GATE.is_permanently_inhibited() {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    let hold = match current.upgrade() {
        Some(hold) => {
            if is_controller_alive(hold.token.helper) != Some(true) {
                fence_unknown(fence);
                return None;
            }
            hold
        }
        None => {
            let request = Request {
                controller: get_current_context(),
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            };
            if !request.is_valid() || !GATE.acquire(request, deadline, &|| false) {
                return None;
            }
            let mut unknown = false;
            let reply = dhclient::acquire_borrow(request, deadline, &|| false, &mut unknown);
            let Some(reply) =
                reply.filter(|r| r.success && r.token.is_valid() && r.token.request == request)
            else {
                if unknown {
                    fence_unknown(fence);
                } else {
                    GATE.release(request);
                }
                return None;
            };
            // From the exact acknowledgement on, every failure retires the token
            let hold = Arc::new(Hold {
                request,
                token: reply.token,
                kernel: Mutex::default(),
                resources: Mutex::default(),
                fence_unknown: fence,
            });
            *hold.resources.lock().unwrap() = Some(pin_resources(&reply)?);
            let mut uncertain = false;
            let kernel = KernelHold::acquire(reply.token.helper, deadline, &mut uncertain);
            if uncertain {
                hold.fence();
            }
            *hold.kernel.lock().unwrap() = Some(kernel?);
            if !register_teardown_guard() {
                hold.fence();
                return None;
            }
            *current = Arc::downgrade(&hold);
            hold
        }
    };
    let observed = observe();
    let alive = is_controller_alive(hold.token.helper);
    if !observed || alive != Some(true) || TEARDOWN.load(Ordering::Acquire) {
        if alive != Some(true) {
            fence_unknown(fence);
        }
        return None;
    }
    Some(hold)
}

pub struct ObservedTarget {
    pub width: i32,
    pub height: i32,
    pub refresh_millihz: u32,
    pub hdr: bool,
    pub capture_output: String,
}

/// The persisted shared-game display owns exactly this device; the encoder probe display and
/// other clients' displays don't, and an ambiguous owner never does
fn is_exact_shared_owner(device_id: &str, shared_guid: &str) -> bool {
    let is_hyphenated = shared_guid.len() == 36
        && shared_guid.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        });
    let Some(expected) = is_hyphenated
        .then(|| uuid::Uuid::parse_str(shared_guid).ok())
        .flatten()
        .filter(|uuid| !uuid.is_nil())
    else {
        return false;
    };
    if device_id.is_empty() {
        return false;
    }
    let expected = windows::core::GUID::from_u128(expected.as_u128());
    let mut matches = 0;
    let targets = sunshine_vd::get_cleanup_targets()
        .into_iter()
        .map(|target| (true, target))
        .chain(
            sudovda::get_cleanup_targets()
                .into_iter()
                .map(|target| (false, target)),
        );
    for (sunshine, (guid, id)) in targets {
        if guid != expected {
            continue;
        }
        let tracked = if sunshine {
            sunshine_vd::does_cleanup_target_match(guid, &id)
        } else {
            sudovda::does_cleanup_target_match(guid, &id)
        };
        matches += 1;
        if id != device_id || !tracked || matches != 1 {
            return false;
        }
    }
    matches == 1
}

/// An existing output's current mode, read while the helper is borrowed so it can't change
pub fn observe_target(
    shared_virtual: bool,
    device_id: &str,
    shared_guid: &str,
    get_capture_outputs: &dyn Fn() -> Vec<String>,
    fence: extern "C" fn(),
) -> Option<(Arc<Hold>, ObservedTarget)> {
    let mut observed = None;
    let hold = observe(
        &mut || {
            observed = read_target(shared_virtual, device_id, shared_guid, get_capture_outputs);
            observed.is_some()
        },
        fence,
    )?;
    Some((hold, observed?))
}

fn read_target(
    shared_virtual: bool,
    device_id: &str,
    shared_guid: &str,
    get_capture_outputs: &dyn Fn() -> Vec<String>,
) -> Option<ObservedTarget> {
    if device_id.is_empty() {
        return None;
    }
    let device = crate::displays::enumerate_devices(true)
        .into_iter()
        .find(|device| device.device_id == device_id)?;
    let info = device.info.filter(|_| !device.display_name.is_empty())?;
    if crate::displays::is_managed_output(device_id)? != shared_virtual
        || (shared_virtual && !is_exact_shared_owner(device_id, shared_guid))
    {
        return None;
    }
    // The enumeration reports no HDR state for both unsupported HDR and failed queries: a
    // query error must not pass as SDR
    let hdr = match info.hdr_state {
        Some(state) => state == display::types::HdrState::Enabled,
        None if crate::displays::is_sdr_only(device_id) => false,
        None => return None,
    };
    let millihz = info.refresh_rate.to_f64().unwrap_or(0.0) * 1000.0;
    let (width, height) = (info.resolution.width, info.resolution.height);
    if !millihz.is_finite()
        || millihz < 1.0
        || millihz > f64::from(u32::MAX)
        || width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
    {
        return None;
    }
    let capture_output = get_capture_outputs()
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(&device.display_name))?;
    Some(ObservedTarget {
        width: width as i32,
        height: height as i32,
        refresh_millihz: millihz.round() as u32,
        hdr,
        capture_output,
    })
}
