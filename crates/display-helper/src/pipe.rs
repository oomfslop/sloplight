//! The client end of the server's private control pipe: length-prefixed frames over an
//! overlapped byte pipe

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use log::{debug, error, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

use display::api::to_wide;

pub struct Endpoint {
    pub pipe_name: String,
    pub parent_pid: u32,
}

/// The server's pipe name and PID; None when missing, repeated or malformed
pub fn parse_endpoint(args: &[String]) -> Option<Endpoint> {
    let (mut name, mut pid) = (None, None);
    for arg in args.iter().skip(1) {
        if let Some(value) = arg.strip_prefix("--ipc-pipe=") {
            let uuid = value.strip_prefix("sunshine_display_helper_")?;
            let valid = name.is_none()
                && uuid.len() == 36
                && uuid.bytes().enumerate().all(|(i, c)| match i {
                    8 | 13 | 18 | 23 => c == b'-',
                    _ => c.is_ascii_hexdigit(),
                });
            if !valid {
                return None;
            }
            name = Some(value.to_owned());
        } else if let Some(value) = arg.strip_prefix("--ipc-parent=") {
            if pid.is_some() || !value.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            pid = Some(value.parse::<u32>().ok().filter(|&p| p != 0)?);
        } else if arg.starts_with("--ipc-handle=") {
            return None;
        }
    }
    Some(Endpoint {
        pipe_name: name?,
        parent_pid: pid?,
    })
}

struct Handle(HANDLE);

// Overlapped I/O on the handle is safe from several threads, each with its own OVERLAPPED
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Connects within 500 ms, as an identification-only client of the expected server process
fn connect(endpoint: &Endpoint) -> Option<Handle> {
    let name = to_wide(&format!(r"\\.\pipe\{}", endpoint.pipe_name));
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut retries = 0;
    let handle = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let result = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_READ_DATA.0 | FILE_WRITE_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED
                    | FILE_FLAGS_AND_ATTRIBUTES(
                        SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
                    ),
                None,
            )
        };
        let error = match result {
            Ok(handle) => break Handle(handle),
            Err(_) => unsafe { GetLastError() },
        };
        retries += 1;
        let wait = remaining.as_millis() as u32;
        if error == ERROR_PIPE_BUSY {
            if retries == 1 || retries % 20 == 0 {
                debug!("Pipe busy, waiting... (retry {retries})");
            }
            let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), wait.min(250)) };
        } else if error == ERROR_FILE_NOT_FOUND {
            if retries == 1 {
                debug!("Pipe not found, waiting for server to create it...");
            }
            sleep(Duration::from_millis(u64::from(wait.min(50))));
        } else {
            error!("CreateFileW failed ({})", error.0);
            return None;
        }
    };
    let mut server_pid = 0;
    let available = unsafe { GetNamedPipeServerProcessId(handle.0, &mut server_pid) }.is_ok();
    if !available || server_pid != endpoint.parent_pid {
        error!(
            "Rejecting pipe server identity for '{}' (expected pid={}, actual pid={server_pid})",
            endpoint.pipe_name, endpoint.parent_pid
        );
        return None;
    }
    Some(handle)
}

enum IoResult {
    Done(usize),
    Timeout,
    Broken,
    Failed,
}

/// One overlapped read or write; a timed out operation is cancelled
fn run_io(
    handle: HANDLE,
    timeout: u32,
    start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> IoResult {
    let Ok(event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return IoResult::Failed;
    };
    let event = Handle(event);
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    if start(&mut overlapped).is_err() {
        let error = unsafe { GetLastError() };
        if error == ERROR_BROKEN_PIPE {
            return IoResult::Broken;
        }
        if error != ERROR_IO_PENDING {
            error!("Pipe I/O failed ({})", error.0);
            return IoResult::Failed;
        }
    }
    let status = unsafe { WaitForSingleObject(event.0, timeout) };
    let mut transferred = 0;
    if status == WAIT_TIMEOUT {
        let _ = unsafe { CancelIoEx(handle, Some(&overlapped)) };
        // The cancelled operation may still have completed
        return match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) } {
            Ok(()) => IoResult::Done(transferred as usize),
            Err(_) => IoResult::Timeout,
        };
    }
    if status != WAIT_OBJECT_0 {
        return IoResult::Failed;
    }
    match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) } {
        Ok(()) => IoResult::Done(transferred as usize),
        Err(_) => {
            let error = unsafe { GetLastError() };
            if [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, ERROR_NO_DATA].contains(&error) {
                warn!("IPC pipe connection to the server was lost.");
                IoResult::Broken
            } else {
                if error != ERROR_OPERATION_ABORTED {
                    error!("GetOverlappedResult failed ({})", error.0);
                }
                IoResult::Failed
            }
        }
    }
}

pub enum Event<'a> {
    Message(&'a [u8]),
    Broken,
}

/// A connected pipe whose reader thread delivers each frame
pub struct Pipe {
    handle: Arc<Handle>,
    connected: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    send_lock: Mutex<()>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl Pipe {
    pub fn connect(endpoint: &Endpoint) -> Option<Self> {
        Some(Self {
            handle: Arc::new(connect(endpoint)?),
            connected: Arc::new(AtomicBool::new(true)),
            running: Arc::new(AtomicBool::new(false)),
            send_lock: Mutex::new(()),
            reader: Mutex::new(None),
        })
    }

    pub fn start(&self, mut on_event: impl FnMut(Event) + Send + 'static) {
        let (handle, connected, running) = (
            self.handle.clone(),
            self.connected.clone(),
            self.running.clone(),
        );
        running.store(true, Ordering::Release);
        *self.reader.lock().unwrap() = Some(std::thread::spawn(move || {
            const MAX_FRAME: usize = 2 << 20;
            let mut received: Vec<u8> = Vec::new();
            let mut buffer = vec![0u8; 65536];
            while running.load(Ordering::Acquire) {
                let result = run_io(handle.0, 1000, |overlapped| unsafe {
                    ReadFile(handle.0, Some(&mut buffer), None, Some(overlapped))
                });
                if !running.load(Ordering::Acquire) {
                    break;
                }
                match result {
                    IoResult::Timeout => continue,
                    IoResult::Done(0) | IoResult::Failed => {
                        connected.store(false, Ordering::Release);
                        return;
                    }
                    IoResult::Broken => {
                        connected.store(false, Ordering::Release);
                        on_event(Event::Broken);
                        return;
                    }
                    IoResult::Done(count) => received.extend_from_slice(&buffer[..count]),
                }
                while received.len() >= 4 {
                    let length = u32::from_le_bytes(received[..4].try_into().unwrap()) as usize;
                    // Resynchronizes past stray unframed bytes
                    if length == 0 || length > MAX_FRAME {
                        received.remove(0);
                        continue;
                    }
                    if received.len() < 4 + length {
                        break;
                    }
                    on_event(Event::Message(&received[4..4 + length]));
                    received.drain(..4 + length);
                }
            }
        }));
    }

    /// Serialized so frames from concurrent replies never interleave
    pub fn send(&self, message: &[u8]) -> bool {
        let _lock = self.send_lock.lock().unwrap();
        let sent = self.connected.load(Ordering::Acquire) && {
            let mut frame = (message.len() as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(message);
            match run_io(self.handle.0, 5000, |overlapped| unsafe {
                WriteFile(self.handle.0, Some(&frame), None, Some(overlapped))
            }) {
                IoResult::Done(count) => count == frame.len(),
                IoResult::Broken => {
                    self.connected.store(false, Ordering::Release);
                    false
                }
                _ => false,
            }
        };
        if !sent {
            warn!("Failed to send message through the pipe (timeout or error)");
        }
        sent
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn get_peer_process_id(&self) -> Option<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeServerProcessId(self.handle.0, &mut pid) }.ok()?;
        (pid != 0).then_some(pid)
    }

    /// Waits for a send in progress so a frame is never cut short
    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        {
            let _lock = self.send_lock.lock().unwrap();
            let _ = unsafe { CancelIoEx(self.handle.0, None) };
            self.connected.store(false, Ordering::Release);
        }
        let reader = self.reader.lock().unwrap().take();
        if let Some(reader) = reader.filter(|r| r.thread().id() != std::thread::current().id()) {
            let _ = reader.join();
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.stop();
    }
}
