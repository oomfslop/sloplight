use std::{
    ffi::{CStr, c_char, c_int},
    ptr,
    sync::{OnceLock, atomic::Ordering},
};

use crate::{
    enet::{enet_deinitialize, enet_initialize},
    platform_sockets::{
        cleanupPlatformSockets, enterLowLatencyMode, exitLowLatencyMode, initializePlatformSockets,
    },
    platform_threads::{ACTIVE_COND_VARS, ACTIVE_EVENTS, ACTIVE_MUTEXES, ACTIVE_THREADS},
};

macro_rules! limelog {
    ($format:expr $(, $argument:expr)* $(,)?) => {
        #[allow(unused_unsafe)]
        unsafe {
            if let Some(log_message) = $crate::connection::ListenerCallbacks.log_message {
                log_message($format.as_ptr() $(, $argument)*);
            }
        }
    };
}
pub(crate) use limelog;

#[cfg(windows)]
struct TicksStart {
    start_ticks: i64,
    ticks_per_second: i64,
}

#[cfg(not(windows))]
enum TicksStart {
    Monotonic(libc::timespec),
    WallClock(libc::timeval),
}

static TICKS_START: OnceLock<TicksStart> = OnceLock::new();

fn get_ticks_start() -> &'static TicksStart {
    TICKS_START.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Performance::{
                QueryPerformanceCounter, QueryPerformanceFrequency,
            };
            let mut start = TicksStart {
                start_ticks: 0,
                ticks_per_second: 0,
            };
            QueryPerformanceFrequency(&mut start.ticks_per_second);
            QueryPerformanceCounter(&mut start.start_ticks);
            start
        }
        #[cfg(not(windows))]
        unsafe {
            let mut start_ts: libc::timespec = std::mem::zeroed();
            // CLOCK_MONOTONIC_RAW is not subject to adjustment by NTP
            if libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut start_ts) == 0 {
                TicksStart::Monotonic(start_ts)
            } else {
                let mut start_tv: libc::timeval = std::mem::zeroed();
                libc::gettimeofday(&mut start_tv, ptr::null_mut());
                TicksStart::WallClock(start_tv)
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltTicksInit() {
    get_ticks_start();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltGetMicroseconds() -> u64 {
    #[cfg(windows)]
    {
        let start = get_ticks_start();
        let mut now = 0;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now) };
        let elapsed = now - start.start_ticks;
        let freq = start.ticks_per_second;
        ((elapsed / freq) * 1_000_000 + ((elapsed % freq) * 1_000_000) / freq) as u64
    }
    #[cfg(not(windows))]
    unsafe {
        match get_ticks_start() {
            TicksStart::Monotonic(start) => {
                let mut now: libc::timespec = std::mem::zeroed();
                libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut now);
                ((now.tv_sec - start.tv_sec) as i64 * 1_000_000
                    + (now.tv_nsec - start.tv_nsec) as i64 / 1000) as u64
            }
            TicksStart::WallClock(start) => {
                let mut now: libc::timeval = std::mem::zeroed();
                libc::gettimeofday(&mut now, ptr::null_mut());
                ((now.tv_sec - start.tv_sec) as i64 * 1_000_000
                    + (now.tv_usec - start.tv_usec) as i64) as u64
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltGetMillis() -> u64 {
    unsafe { PltGetMicroseconds() / 1000 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PltSafeStrcpy(
    dest: *mut c_char,
    dest_size: usize,
    src: *const c_char,
) -> bool {
    debug_assert!(dest_size > 0);

    unsafe {
        // In debug builds, do the same little trick that MSVC
        // does to ensure the entire buffer is writable.
        if cfg!(debug_assertions) {
            ptr::write_bytes(dest, 0xFE, dest_size);
        }

        let src = CStr::from_ptr(src).to_bytes_with_nul();
        if src.len() > dest_size {
            debug_assert!(false);
            *dest = 0;
            return false;
        }

        ptr::copy_nonoverlapping(src.as_ptr().cast(), dest, src.len());
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initializePlatform() -> c_int {
    unsafe {
        PltTicksInit();

        let err = initializePlatformSockets();
        if err != 0 {
            return err;
        }

        let err = enet_initialize();
        if err != 0 {
            return err;
        }

        enterLowLatencyMode();
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cleanupPlatform() {
    unsafe {
        exitLowLatencyMode();
        cleanupPlatformSockets();
        enet_deinitialize();
    }

    debug_assert!(ACTIVE_THREADS.load(Ordering::SeqCst) == 0);
    debug_assert!(ACTIVE_MUTEXES.load(Ordering::SeqCst) == 0);
    debug_assert!(ACTIVE_EVENTS.load(Ordering::SeqCst) == 0);
    debug_assert!(ACTIVE_COND_VARS.load(Ordering::SeqCst) == 0);
}
