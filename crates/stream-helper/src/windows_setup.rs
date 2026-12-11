use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Diagnostics::Debug::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId};
use windows::core::{s, w};

pub fn run() {
    unsafe {
        SetUnhandledExceptionFilter(Some(write_crash_dump));

        // Let us see the true VBlank rather than DWM's approximation. This must be called
        // before the first swapchain is created, and is only there on Windows 11 22H2+.
        if let Ok(dxgi) = LoadLibraryExW(w!("dxgi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            && let Some(disable) = GetProcAddress(dxgi, s!("DXGIDisableVBlankVirtualization"))
        {
            disable();
        }
    }
}

unsafe extern "system" fn write_crash_dump(exception: *const EXCEPTION_POINTERS) -> i32 {
    static HIT_UNHANDLED_EXCEPTION: AtomicBool = AtomicBool::new(false);
    // Only write a dump for the first unhandled exception
    if !HIT_UNHANDLED_EXCEPTION.swap(true, Ordering::Relaxed) {
        let path = crate::log::get_log_dir().join(format!("Moonlight-{}.dmp", std::process::id()));
        let info = MINIDUMP_EXCEPTION_INFORMATION {
            ThreadId: unsafe { GetCurrentThreadId() },
            ExceptionPointers: exception.cast_mut(),
            ClientPointers: false.into(),
        };
        let kind = MiniDumpWithIndirectlyReferencedMemory
            | MiniDumpIgnoreInaccessibleMemory
            | MiniDumpWithUnloadedModules
            | MiniDumpWithThreadInfo;
        let result = std::fs::File::create(&path).map_err(windows::core::Error::from).and_then(|file| unsafe {
            MiniDumpWriteDump(GetCurrentProcess(), GetCurrentProcessId(), HANDLE(file.as_raw_handle()), kind, Some(&info), None, None)
        });
        match result {
            Ok(()) => error!("Unhandled exception! Minidump written to: {}", path.display()),
            Err(e) => error!("Unhandled exception! Failed to write dump: {e}"),
        }
    }
    // Let the program crash and WER collect a dump
    EXCEPTION_CONTINUE_SEARCH
}
