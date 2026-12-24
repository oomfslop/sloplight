//! One end of an overlapped byte pipe

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::{debug, error, warn};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
    GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WRITE_DAC, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

/// FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE: CreateFileW adds
/// FILE_READ_ATTRIBUTES for pipe clients anyway, and GENERIC_WRITE would also grant
/// FILE_CREATE_PIPE_INSTANCE
pub const CLIENT_ACCESS: u32 = 0x0010_0083;

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The first and only instance of the pipe; default security without `sddl`
pub fn create_server(name: &str, sddl: Option<&str>) -> Option<OwnedHandle> {
    let name = to_wide(&format!(r"\\.\pipe\{name}"));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    if let Some(sddl) = sddl
        && unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(to_wide(sddl).as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .is_err()
    {
        error!("Failed to init security descriptor");
        return None;
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX
                | FILE_FLAG_OVERLAPPED
                | FILE_FLAG_FIRST_PIPE_INSTANCE
                | FILE_FLAGS_AND_ATTRIBUTES(WRITE_DAC.0),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            sddl.is_some().then_some(&raw const attributes),
        )
    };
    let error = unsafe { GetLastError() };
    if sddl.is_some() {
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    }
    if handle.is_invalid() {
        error!("CreateNamedPipeW failed ({})", error.0);
        return None;
    }
    Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// Opens the pipe once the server created it, as a client it can identify but not impersonate
pub fn open_client(name: &str, timeout: Duration) -> Option<OwnedHandle> {
    let name = to_wide(&format!(r"\\.\pipe\{name}"));
    let deadline = Instant::now() + timeout;
    let mut retries = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let error = match unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                CLIENT_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED
                    | FILE_FLAGS_AND_ATTRIBUTES(
                        SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
                    ),
                None,
            )
        } {
            Ok(handle) => return Some(unsafe { OwnedHandle::from_raw_handle(handle.0) }),
            Err(_) => unsafe { GetLastError() },
        };
        retries += 1;
        let wait = remaining.as_millis() as u32;
        if error == ERROR_PIPE_BUSY {
            if retries == 1 || retries % 20 == 0 {
                debug!("Pipe busy, waiting... (retry {retries})");
            }
            let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), wait.clamp(1, 250)) };
        } else if error == ERROR_FILE_NOT_FOUND {
            if retries == 1 {
                debug!("Pipe not found, waiting for server to create it...");
            }
            sleep(Duration::from_millis(u64::from(wait.min(50))));
        } else {
            error!("CreateFileW failed ({})", error.0);
            return None;
        }
    }
}

pub struct Pipe {
    handle: OwnedHandle,
    connected: AtomicBool,
}

enum Io {
    Done(u32),
    Timeout,
    /// The operation didn't start
    Rejected(WIN32_ERROR),
    Failed(WIN32_ERROR),
    WaitFailed,
}

impl Pipe {
    /// A server's end isn't connected until `connect` finds a client
    pub fn new(handle: OwnedHandle, connected: bool) -> Self {
        Self {
            handle,
            connected: AtomicBool::new(connected),
        }
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    /// One overlapped operation, cancelled when it times out
    fn run_io(
        &self,
        timeout_ms: u32,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Option<Io> {
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(event.as_raw_handle()),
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
        let status = unsafe { WaitForSingleObject(overlapped.hEvent, timeout_ms) };
        if status != WAIT_OBJECT_0 {
            let _ = unsafe { CancelIoEx(self.raw(), Some(&overlapped)) };
        }
        let result =
            unsafe { GetOverlappedResult(self.raw(), &overlapped, &mut transferred, true) };
        // An operation that beat its cancellation counts
        Some(match result {
            Ok(()) => Io::Done(transferred),
            Err(_) if status == WAIT_TIMEOUT => Io::Timeout,
            Err(_) if status != WAIT_OBJECT_0 => Io::WaitFailed,
            Err(_) => Io::Failed(unsafe { GetLastError() }),
        })
    }

    pub fn send(&self, bytes: &[u8], timeout_ms: i32) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return false;
        }
        let raw = self.raw();
        let Some(result) = self.run_io(timeout_ms.max(0) as u32, |overlapped| unsafe {
            WriteFile(raw, Some(bytes), None, Some(overlapped))
        }) else {
            error!(
                "Failed to create I/O context for send operation, error={}",
                unsafe { GetLastError() }.0
            );
            return false;
        };
        match result {
            Io::Done(written) => written as usize == bytes.len(),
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

    /// None on a timeout
    pub fn receive(&self, buffer: &mut [u8], timeout_ms: i32) -> Option<Result<usize, ()>> {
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

    /// Waits for a client of this server's end. A client that left early occupies the pipe until
    /// it's disconnected.
    pub fn connect(&self, timeout_ms: i32) {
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
                self.disconnect();
                false
            }
            Some(Io::Failed(error)) => {
                if error != ERROR_OPERATION_ABORTED {
                    error!("GetOverlappedResult failed in connect, error={}", error.0);
                }
                self.disconnect();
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

    /// The client's
    pub fn get_peer_process_id(&self) -> Option<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(self.raw(), &mut pid) }.ok()?;
        (pid != 0).then_some(pid)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn disconnect(&self) {
        self.connected.store(false, Ordering::Release);
        let _ = unsafe { CancelIoEx(self.raw(), None) };
        let _ = unsafe { DisconnectNamedPipe(self.raw()) };
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.disconnect();
    }
}
