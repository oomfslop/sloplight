use std::{
    ffi::{c_char, c_int, c_void},
    ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        LibraryLoader::{GetModuleHandleA, GetProcAddress},
        Threading::{
            AcquireSRWLockExclusive, CONDITION_VARIABLE, CreateEventW, CreateThread,
            GetCurrentThread, INFINITE, InitializeConditionVariable, InitializeSRWLock,
            ReleaseSRWLockExclusive, ResetEvent, SRWLOCK, SetEvent, SleepConditionVariableSRW,
            SleepEx, TryAcquireSRWLockExclusive, WaitForSingleObjectEx, WakeAllConditionVariable,
            WakeConditionVariable,
        },
    },
};

#[cfg(windows)]
pub type PltMutex = SRWLOCK;
#[cfg(not(windows))]
pub type PltMutex = libc::pthread_mutex_t;

#[cfg(windows)]
pub type PltCond = CONDITION_VARIABLE;
#[cfg(not(windows))]
pub type PltCond = libc::pthread_cond_t;

#[repr(C)]
pub struct PltThread {
    #[cfg(windows)]
    pub handle: HANDLE,
    #[cfg(not(windows))]
    pub thread: libc::pthread_t,
    pub cancelled: AtomicBool,
}

#[cfg(windows)]
pub type PltEvent = HANDLE;

#[cfg(not(windows))]
#[repr(C)]
pub struct PltEvent {
    pub mutex: PltMutex,
    pub cond: PltCond,
    pub signalled: bool,
}

pub static ACTIVE_THREADS: AtomicI32 = AtomicI32::new(0);
pub static ACTIVE_MUTEXES: AtomicI32 = AtomicI32::new(0);
pub static ACTIVE_EVENTS: AtomicI32 = AtomicI32::new(0);
pub static ACTIVE_COND_VARS: AtomicI32 = AtomicI32::new(0);

struct ThreadContext {
    entry: unsafe extern "C" fn(context: *mut c_void),
    context: *mut c_void,
    name: *const c_char,
}

#[cfg(windows)]
unsafe fn set_thread_name_win32(name: *const c_char) {
    unsafe {
        // This function is only supported on Windows 10 RS1 and later
        let Some(set_thread_description) = GetProcAddress(
            GetModuleHandleA(c"kernel32.dll".as_ptr().cast()),
            c"SetThreadDescription".as_ptr().cast(),
        ) else {
            return;
        };
        let set_thread_description: unsafe extern "system" fn(HANDLE, *const u16) -> i32 =
            std::mem::transmute(set_thread_description);

        // mbstowcs_s() in the C locale widens each byte, _TRUNCATE keeps 15 chars plus NUL
        let mut name_w = [0u16; 16];
        for (wide, &byte) in name_w[..15]
            .iter_mut()
            .zip(std::ffi::CStr::from_ptr(name).to_bytes())
        {
            *wide = byte as u16;
        }
        set_thread_description(GetCurrentThread(), name_w.as_ptr());
    }
}

#[cfg(windows)]
unsafe extern "system" fn thread_proc(context: *mut c_void) -> u32 {
    unsafe {
        let ctx = Box::from_raw(context.cast::<ThreadContext>());
        set_thread_name_win32(ctx.name);
        (ctx.entry)(ctx.context);
    }
    0
}

#[cfg(not(windows))]
extern "C" fn thread_proc(context: *mut c_void) -> *mut c_void {
    unsafe {
        let ctx = Box::from_raw(context.cast::<ThreadContext>());

        #[cfg(target_vendor = "apple")]
        {
            unsafe extern "C" {
                fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int)
                -> c_int;
            }
            libc::pthread_setname_np(ctx.name);
            // Every common-c thread sits on the latency path (receive, depacketize,
            // control). Ask for user-interactive QoS so they stay on performance cores.
            pthread_set_qos_class_self_np(0x21 /* QOS_CLASS_USER_INTERACTIVE */, 0);
        }
        #[cfg(not(target_vendor = "apple"))]
        libc::pthread_setname_np(libc::pthread_self(), ctx.name);

        (ctx.entry)(ctx.context);
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltSleepMs(ms: u32) {
    #[cfg(windows)]
    unsafe {
        SleepEx(ms, 0);
    }
    #[cfg(not(windows))]
    {
        let mut req = libc::timespec {
            tv_sec: (ms / 1000) as libc::time_t,
            tv_nsec: (ms % 1000) as libc::c_long * 1_000_000,
        };
        while unsafe { libc::nanosleep(&req, &mut req) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        {}
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltSleepMsInterruptible(thread: *mut PltThread, mut ms: u32) {
    while ms > 0 && !unsafe { PltIsThreadInterrupted(thread) } {
        // The maximum amount of time before observing an interrupt
        let ms_to_sleep = ms.min(50);
        unsafe { PltSleepMs(ms_to_sleep) };
        ms -= ms_to_sleep;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltCreateMutex(mutex: *mut PltMutex) -> c_int {
    #[cfg(windows)]
    unsafe {
        InitializeSRWLock(mutex);
    }
    #[cfg(not(windows))]
    {
        let err = unsafe { libc::pthread_mutex_init(mutex, ptr::null()) };
        if err != 0 {
            return err;
        }
    }
    #[cfg(debug_assertions)]
    ACTIVE_MUTEXES.fetch_add(1, Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltDeleteMutex(mutex: *mut PltMutex) {
    debug_assert!(ACTIVE_MUTEXES.fetch_sub(1, Ordering::SeqCst) > 0);
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_mutex_destroy(mutex);
    }
    #[cfg(windows)]
    let _ = mutex;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltLockMutex(mutex: *mut PltMutex) {
    #[cfg(windows)]
    unsafe {
        AcquireSRWLockExclusive(mutex);
    }
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_mutex_lock(mutex);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltTryLockMutex(mutex: *mut PltMutex) -> bool {
    #[cfg(windows)]
    unsafe {
        TryAcquireSRWLockExclusive(mutex)
    }
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_mutex_trylock(mutex) == 0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltUnlockMutex(mutex: *mut PltMutex) {
    #[cfg(windows)]
    unsafe {
        ReleaseSRWLockExclusive(mutex);
    }
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_mutex_unlock(mutex);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltJoinThread(thread: *mut PltThread) {
    debug_assert!(ACTIVE_THREADS.fetch_sub(1, Ordering::SeqCst) > 0);
    #[cfg(windows)]
    unsafe {
        WaitForSingleObjectEx((*thread).handle, INFINITE, 0);
        CloseHandle((*thread).handle);
    }
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_join((*thread).thread, ptr::null_mut());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltDetachThread(thread: *mut PltThread) {
    debug_assert!(ACTIVE_THREADS.fetch_sub(1, Ordering::SeqCst) > 0);
    #[cfg(windows)]
    unsafe {
        // According MSDN:
        // "Closing a thread handle does not terminate the associated thread or remove the thread object."
        CloseHandle((*thread).handle);
    }
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_detach((*thread).thread);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltIsThreadInterrupted(thread: *mut PltThread) -> bool {
    unsafe { (*thread).cancelled.load(Ordering::Acquire) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltInterruptThread(thread: *mut PltThread) {
    unsafe { (*thread).cancelled.store(true, Ordering::Release) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltCreateThread(
    name: *const c_char,
    entry: unsafe extern "C" fn(context: *mut c_void),
    context: *mut c_void,
    thread: *mut PltThread,
) -> c_int {
    let ctx = Box::into_raw(Box::new(ThreadContext {
        entry,
        context,
        name,
    }));

    unsafe {
        ptr::write(&raw mut (*thread).cancelled, AtomicBool::new(false));

        #[cfg(windows)]
        {
            let handle = CreateThread(
                ptr::null(),
                0,
                Some(thread_proc),
                ctx.cast(),
                0,
                ptr::null_mut(),
            );
            (*thread).handle = handle;
            if handle.is_null() {
                drop(Box::from_raw(ctx));
                return -1;
            }
        }
        #[cfg(not(windows))]
        {
            let err = libc::pthread_create(
                &raw mut (*thread).thread,
                ptr::null(),
                thread_proc,
                ctx.cast(),
            );
            if err != 0 {
                drop(Box::from_raw(ctx));
                return err;
            }
        }
    }

    #[cfg(debug_assertions)]
    ACTIVE_THREADS.fetch_add(1, Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltCreateEvent(event: *mut PltEvent) -> c_int {
    unsafe {
        #[cfg(windows)]
        {
            *event = CreateEventW(ptr::null(), 1, 0, ptr::null());
            if (*event).is_null() {
                return -1;
            }
        }
        #[cfg(not(windows))]
        {
            if PltCreateMutex(&raw mut (*event).mutex) < 0 {
                return -1;
            }
            if PltCreateConditionVariable(&raw mut (*event).cond, &raw mut (*event).mutex) < 0 {
                PltDeleteMutex(&raw mut (*event).mutex);
                return -1;
            }
            (*event).signalled = false;
        }
    }
    #[cfg(debug_assertions)]
    ACTIVE_EVENTS.fetch_add(1, Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltCloseEvent(event: *mut PltEvent) {
    debug_assert!(ACTIVE_EVENTS.fetch_sub(1, Ordering::SeqCst) > 0);
    unsafe {
        #[cfg(windows)]
        CloseHandle(*event);
        #[cfg(not(windows))]
        {
            PltDeleteConditionVariable(&raw mut (*event).cond);
            PltDeleteMutex(&raw mut (*event).mutex);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltSetEvent(event: *mut PltEvent) {
    unsafe {
        #[cfg(windows)]
        SetEvent(*event);
        #[cfg(not(windows))]
        {
            PltLockMutex(&raw mut (*event).mutex);
            (*event).signalled = true;
            PltUnlockMutex(&raw mut (*event).mutex);
            PltBroadcastConditionVariable(&raw mut (*event).cond);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltClearEvent(event: *mut PltEvent) {
    unsafe {
        #[cfg(windows)]
        ResetEvent(*event);
        #[cfg(not(windows))]
        {
            PltLockMutex(&raw mut (*event).mutex);
            (*event).signalled = false;
            PltUnlockMutex(&raw mut (*event).mutex);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltWaitForEvent(event: *mut PltEvent) {
    unsafe {
        #[cfg(windows)]
        WaitForSingleObjectEx(*event, INFINITE, 0);
        #[cfg(not(windows))]
        {
            PltLockMutex(&raw mut (*event).mutex);
            while !(*event).signalled {
                PltWaitForConditionVariable(&raw mut (*event).cond, &raw mut (*event).mutex);
            }
            PltUnlockMutex(&raw mut (*event).mutex);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltCreateConditionVariable(
    cond: *mut PltCond,
    mutex: *mut PltMutex,
) -> c_int {
    let _ = mutex;
    unsafe {
        #[cfg(windows)]
        InitializeConditionVariable(cond);
        #[cfg(not(windows))]
        libc::pthread_cond_init(cond, ptr::null());
    }
    #[cfg(debug_assertions)]
    ACTIVE_COND_VARS.fetch_add(1, Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltDeleteConditionVariable(cond: *mut PltCond) {
    debug_assert!(ACTIVE_COND_VARS.fetch_sub(1, Ordering::SeqCst) > 0);
    #[cfg(not(windows))]
    unsafe {
        libc::pthread_cond_destroy(cond);
    }
    #[cfg(windows)]
    let _ = cond;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltSignalConditionVariable(cond: *mut PltCond) {
    unsafe {
        #[cfg(windows)]
        WakeConditionVariable(cond);
        #[cfg(not(windows))]
        libc::pthread_cond_signal(cond);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltBroadcastConditionVariable(cond: *mut PltCond) {
    unsafe {
        #[cfg(windows)]
        WakeAllConditionVariable(cond);
        #[cfg(not(windows))]
        libc::pthread_cond_broadcast(cond);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltWaitForConditionVariable(cond: *mut PltCond, mutex: *mut PltMutex) {
    unsafe {
        #[cfg(windows)]
        SleepConditionVariableSRW(cond, mutex, INFINITE, 0);
        #[cfg(not(windows))]
        libc::pthread_cond_wait(cond, mutex);
    }
}
