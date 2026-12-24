//! The server's end of the Windows Graphics Capture helper: its process, control pipe and shared
//! frame

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};

use helper_ipc::pipe::{CLIENT_ACCESS, Pipe, create_server};
use helper_ipc::wgc::{
    ACK, Config, DESKTOP_SWITCH, FLAG_ALLOW_BUFFER_DECREASE, FLAG_DRAIN_TO_LATEST, FLAG_FORCE_SDR,
    FLAG_HIDE_CURSOR, Handshake, Message, MetadataView, SharedFrame, UPDATE_ADMISSION_FPS,
    UPDATE_CURSOR_VISIBLE, Update, acquire_mutex,
};
use log::{debug, error, info, warn};
use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GetLastError, HANDLE, LUID, S_OK, WAIT_ABANDONED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Device1, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIKeyedMutex};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
};
use windows::core::{HRESULT, Interface};

use crate::win::{self, borrow, own};
use crate::{dhhost, settings, spawn};

#[repr(C)]
#[derive(Clone, Copy)]
struct Options {
    framerate: c_int,
    framerate_x100: c_int,
    dynamic_range: bool,
    prefer_sdr_10bit: bool,
    force_sdr: bool,
    rtx_hdr_active: bool,
    vrr_low_latency: bool,
    advanced_color: bool,
}

impl Options {
    fn get_target_fps(&self) -> i32 {
        if self.framerate > 0 {
            self.framerate
        } else if self.framerate_x100 > 0 {
            (self.framerate_x100.saturating_add(50) / 100).max(1)
        } else {
            60
        }
    }
}

/// platf::capture_e
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
enum Status {
    Ok,
    Reinit,
    Timeout,
    Interrupted,
    Error,
}

#[repr(C)]
struct State {
    stop_requested: bool,
    initialized: bool,
    should_swap_to_dxgi: bool,
    should_reinit: bool,
}

type NoteAdapter = unsafe extern "C" fn(luid: *const LUID, display_name: *const c_char);

static LAST_DESKTOP_SWITCH: Mutex<Option<Instant>> = Mutex::new(None);
static RECORD_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Which helper frame the shared texture holds. A reader holding its keyed mutex gets the ID and
/// timestamp of exactly the pixels it is about to read. Images still queued for an encoder keep
/// it across a session reinit.
pub struct FrameRecord {
    view: MetadataView,
    /// A restarted helper starts its frame IDs again
    generation: u64,
}

struct SharedState {
    stop_requested: AtomicBool,
    initialized: AtomicBool,
    should_swap_to_dxgi: AtomicBool,
    should_reinit: AtomicBool,
    /// Kept across helper restarts
    admission_fps: AtomicI32,
    pipe: Mutex<Option<Arc<Pipe>>>,
}

impl SharedState {
    fn is_stopped(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn request_reinit(&self) {
        self.should_reinit.store(true, Ordering::Release);
        self.initialized.store(false, Ordering::Release);
    }

    fn note_desktop_switch(&self) {
        *LAST_DESKTOP_SWITCH.lock().unwrap() = Some(Instant::now());
        info!(
            "WGC helper reported a desktop switch; forcing capture reinit and preferring DXGI fallback"
        );
        self.should_swap_to_dxgi.store(true, Ordering::Release);
    }

    fn send_update(&self, kind: u32, value: i32) -> bool {
        let pipe = self.pipe.lock().unwrap().clone();
        pipe.is_some_and(|pipe| pipe.send(Update { kind, value }.as_bytes(), 5000))
    }

    fn set_admission_fps(&self, fps: i32) -> bool {
        if fps <= 0 {
            return false;
        }
        self.admission_fps.store(fps, Ordering::SeqCst);
        if !self.initialized.load(Ordering::SeqCst) {
            return true;
        }
        self.send_update(UPDATE_ADMISSION_FPS, fps)
    }

    /// Until the pipe breaks or is disconnected
    fn watch_pipe(&self, pipe: &Pipe) {
        let mut buffer = [0u8; 256];
        while pipe.is_connected() {
            match pipe.receive(&mut buffer, 1000) {
                None => {}
                Some(Ok(count)) if count > 0 => {
                    if buffer[..count].contains(&DESKTOP_SWITCH) {
                        self.note_desktop_switch();
                    }
                }
                Some(_) => {
                    // The pipe was still ours if this wasn't our disconnect
                    if self.initialized.load(Ordering::Acquire) {
                        warn!("Broken pipe detected, forcing re-init");
                        self.should_reinit.store(true, Ordering::Release);
                    }
                    pipe.disconnect();
                }
            }
        }
    }
}

struct Helper {
    process: OwnedHandle,
    pid: u32,
    /// Ends the helper with us
    _group: spawn::Group,
}

impl Helper {
    fn launch(arguments: &str) -> Option<Self> {
        let path = std::env::current_exe()
            .ok()?
            .parent()?
            .join(r"tools\sunshine_wgc_capture.exe");
        let Some((process, pid)) = dhhost::launch_tool(&path, arguments, false, false) else {
            error!(
                "Failed to start sunshine_wgc_capture executable at: {}",
                path.display()
            );
            return None;
        };
        let group = spawn::Group::default();
        group.add(&process);
        Some(Self {
            process,
            pid,
            _group: group,
        })
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        (unsafe { WaitForSingleObject(borrow(&self.process), timeout_ms) }) == WAIT_OBJECT_0
    }
}

struct Frame {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    texture_handle: OwnedHandle,
    ready: OwnedHandle,
    record: Arc<FrameRecord>,
}

/// What the capture thread uses
struct Capture {
    options: Options,
    display_name: String,
    device: ID3D11Device,
    helper: Option<Helper>,
    last_helper_stop: Option<Instant>,
    watcher: Option<JoinHandle<()>>,
    frame: Option<Frame>,
    last_frame_id: i64,
    cursor_visible: bool,
    sent_cursor_visible: bool,
    frames: u64,
    slow_event_waits: u64,
    slow_mutex_waits: u64,
}

pub struct Session {
    shared: Arc<SharedState>,
    capture: Mutex<Capture>,
}

fn get_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn get_user_sddl() -> Option<String> {
    if !win::is_running_as_system() {
        return None;
    }
    let user = win::get_user_token(false).and_then(|token| win::get_token_user_sid(&token).ok());
    Some(match user {
        Some(user) => format!("D:P(A;;GA;;;SY)(A;;0x{CLIENT_ACCESS:x};;;{user})"),
        None => {
            warn!("No user token available; creating SYSTEM-only pipe ACL.");
            "D:P(A;;GA;;;SY)".to_owned()
        }
    })
}

/// Waits until the helper connects, and nobody else
fn accept(pipe: &Pipe, helper: &Helper, timeout: Duration, shared: &SharedState) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !shared.is_stopped() {
        pipe.connect(100);
        if pipe.is_connected() {
            if pipe.get_peer_process_id() == Some(helper.pid) {
                return true;
            }
            warn!("Rejecting a pipe client that isn't the WGC helper");
            pipe.disconnect();
        } else if helper.wait(0) {
            return false;
        }
    }
    false
}

/// Moves the connection to a data pipe the helper alone is told of; the control pipe if it can't
fn open_data_pipe(
    control: Pipe,
    sddl: Option<&str>,
    helper: &Helper,
    shared: &SharedState,
) -> Pipe {
    let name = create_pipe_name();
    let mut handshake = Handshake::zeroed();
    for (to, from) in handshake.pipe_name.iter_mut().zip(name.encode_utf16()) {
        *to = from;
    }
    if !control.send(handshake.as_bytes(), 5000) {
        debug!("Anonymous handshake: unable to send handshake message; using control pipe.");
        return control;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reply = [0u8; 1];
    while control.is_connected() && !shared.is_stopped() && Instant::now() < deadline {
        match control.receive(&mut reply, 100) {
            None => continue,
            Some(Ok(1)) if reply[0] == ACK => {
                let Some(server) = create_server(&name, sddl) else {
                    warn!("Anonymous handshake: failed to create data pipe; using control pipe.");
                    return control;
                };
                let data = Pipe::new(server, false);
                if accept(&data, helper, Duration::from_secs(5), shared) {
                    return data;
                }
                warn!(
                    "Anonymous handshake: client did not connect to data pipe; using control pipe."
                );
                return control;
            }
            Some(_) => break,
        }
    }
    debug!("Anonymous handshake: ACK not received; using control pipe.");
    control
}

fn create_pipe_name() -> String {
    uuid::Uuid::new_v4()
        .braced()
        .encode_upper(&mut uuid::Uuid::encode_buffer())
        .to_owned()
}

impl Capture {
    fn flush(&self) {
        if let Ok(context) = unsafe { self.device.GetImmediateContext() } {
            unsafe { context.Flush() };
        }
    }

    fn close_connection(&mut self, shared: &SharedState) {
        let pipe = shared.pipe.lock().unwrap().take();
        if let Some(pipe) = pipe {
            debug!("WGC IPC teardown: host stopping control pipe");
            pipe.disconnect();
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        self.frame = None;
    }

    fn stop_helper(&mut self) {
        let Some(helper) = self.helper.take() else {
            return;
        };
        if !helper.wait(0)
            && unsafe { TerminateProcess(borrow(&helper.process), 1) }.is_err()
            && !helper.wait(0)
        {
            warn!(
                "TerminateProcess failed, error={}",
                unsafe { GetLastError() }.0
            );
        }
        if !helper.wait(3000) {
            warn!(
                "WGC helper did not exit within 3000ms after termination request; continuing teardown."
            );
        }
        self.last_helper_stop = Some(Instant::now());
    }

    fn get_adapter_luid(&self) -> Option<LUID> {
        let adapter = self
            .device
            .cast::<IDXGIDevice>()
            .and_then(|device| unsafe { device.GetAdapter() })
            .and_then(|adapter| unsafe { adapter.GetDesc() });
        match adapter {
            Ok(description) => Some(description.AdapterLuid),
            Err(e) => {
                warn!("Finding the capture adapter failed ({e}); default adapter will be used");
                None
            }
        }
    }

    fn create_config(&self, admission_fps: i32) -> Config {
        let options = &self.options;
        let mut flags = FLAG_DRAIN_TO_LATEST | FLAG_ALLOW_BUFFER_DECREASE;
        if options.rtx_hdr_active {
            // TrueHDR makes the HDR frame itself, and its NGX input takes only SDR formats
            flags |= FLAG_FORCE_SDR;
        }
        if !self.cursor_visible {
            flags |= FLAG_HIDE_CURSOR;
        }
        let mut config = Config {
            // dynamicRange is also set for 10-bit SDR, which needs no FP16 capture
            dynamic_range: (options.dynamic_range
                && !options.prefer_sdr_10bit
                && !options.force_sdr)
                .into(),
            advanced_color: options.advanced_color.into(),
            log_level: settings::get().sunshine.min_log_level,
            // A longer interval than 1 ms makes WGC's frames uneven
            min_update_interval: 10_000,
            target_fps: options.get_target_fps(),
            initial_buffers: 1,
            // VRR trades burst resilience for latency
            max_buffers: if options.vrr_low_latency { 1 } else { 2 },
            flags,
            admission_fps,
            ..Config::zeroed()
        };
        for (to, from) in config.display_name[..31]
            .iter_mut()
            .zip(self.display_name.encode_utf16())
        {
            *to = from;
        }
        config
    }

    fn initialize(&mut self, shared: &Arc<SharedState>, note: NoteAdapter) {
        self.close_connection(shared);
        self.last_frame_id = 0;
        shared.should_reinit.store(false, Ordering::Release);
        shared.should_swap_to_dxgi.store(false, Ordering::Release);
        // Overlapping helpers and rapid restarts destabilize NVIDIA's driver
        self.stop_helper();
        if let Some(stopped) = self.last_helper_stop {
            sleep(Duration::from_millis(200).saturating_sub(stopped.elapsed()));
        }
        self.flush();
        if self.start(shared, note).is_none() {
            self.close_connection(shared);
            self.stop_helper();
        }
    }

    fn start(&mut self, shared: &Arc<SharedState>, note: NoteAdapter) -> Option<()> {
        let name = create_pipe_name();
        let sddl = get_user_sddl();
        let Some(control) = create_server(&name, sddl.as_deref()) else {
            error!("IPC pipe setup failed for WGC session; aborting");
            return None;
        };
        let control = Pipe::new(control, false);
        let helper = self.helper.insert(Helper::launch(&name)?);
        if !accept(&control, helper, Duration::from_secs(5), shared) {
            if !shared.is_stopped() {
                error!("Helper failed to connect to control pipe within timeout");
            }
            return None;
        }
        let pipe = open_data_pipe(control, sddl.as_deref(), helper, shared);
        let admission_fps = shared.admission_fps.load(Ordering::SeqCst);
        let mut config = self.create_config(admission_fps);
        if let Some(luid) = self.get_adapter_luid() {
            config.adapter_luid = luid;
            let display_name = std::ffi::CString::new(self.display_name.as_str()).ok()?;
            unsafe { note(&luid, display_name.as_ptr()) };
        }
        if shared.is_stopped() {
            return None;
        }
        if !pipe.send(config.as_bytes(), 5000) {
            error!("Failed to send configuration data to helper process");
            return None;
        }
        let frame = self.receive_frame(&pipe, shared)?;
        self.last_frame_id = frame.record.view.read().map_or(0, |(id, _)| id);
        self.frame = Some(frame);
        self.sent_cursor_visible = self.cursor_visible;

        let pipe = Arc::new(pipe);
        *shared.pipe.lock().unwrap() = Some(pipe.clone());
        shared.initialized.store(true, Ordering::SeqCst);
        let state = shared.clone();
        self.watcher = Some(std::thread::spawn(move || state.watch_pipe(&pipe)));
        let latest = shared.admission_fps.load(Ordering::SeqCst);
        if latest != admission_fps {
            shared.set_admission_fps(latest);
        }
        Some(())
    }

    fn receive_frame(&self, pipe: &Pipe, shared: &SharedState) -> Option<Frame> {
        let helper = self.helper.as_ref()?;
        let start = Instant::now();
        let mut next_log = Duration::from_secs(3);
        let mut received = Vec::new();
        let mut buffer = [0u8; 256];
        loop {
            // A late ACK of the control pipe, and desktop switches before the frame
            while let Some(&kind) = received
                .first()
                .filter(|kind| [ACK, DESKTOP_SWITCH].contains(kind))
            {
                received.remove(0);
                if kind == DESKTOP_SWITCH {
                    shared.note_desktop_switch();
                }
            }
            if let Some(frame) = SharedFrame::read(&received) {
                if received[size_of::<SharedFrame>()..].contains(&DESKTOP_SWITCH) {
                    shared.note_desktop_switch();
                }
                return self.open_frame(helper, &frame);
            }
            if shared.is_stopped() {
                return None;
            }
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_secs(15) {
                error!("Timed out waiting for handle data from helper process (15s)");
                break;
            }
            if elapsed >= next_log {
                warn!(
                    "Still waiting for WGC helper shared handles after {}ms; helper startup may be delayed by system load.",
                    elapsed.as_millis()
                );
                next_log += Duration::from_secs(3);
            }
            match pipe.receive(&mut buffer, 250) {
                None => {}
                Some(Ok(count)) if count > 0 => received.extend_from_slice(&buffer[..count]),
                Some(_) => {
                    if helper.wait(250) {
                        let mut code = 0;
                        let _ = unsafe { GetExitCodeProcess(borrow(&helper.process), &mut code) };
                        error!(
                            "WGC helper exited before sending shared handle data (exit_code={code})"
                        );
                    } else {
                        warn!("Broken pipe while waiting for handle data from helper process");
                    }
                    break;
                }
            }
        }
        error!("Failed to receive handle data from WGC helper process.");
        None
    }

    fn open_frame(&self, helper: &Helper, frame: &SharedFrame) -> Option<Frame> {
        // The helper has no access to our process, so we take its handles
        let duplicate = |value: u64, name: &str| {
            let mut handle = HANDLE::default();
            if let Err(e) = unsafe {
                DuplicateHandle(
                    borrow(&helper.process),
                    HANDLE(value as *mut c_void),
                    GetCurrentProcess(),
                    &mut handle,
                    0,
                    false,
                    DUPLICATE_SAME_ACCESS,
                )
            } {
                error!("Failed to duplicate WGC {name} handle from helper process: {e}");
                return None;
            }
            Some(own(handle))
        };
        // -1 to -6 are pseudo handles, of a process or thread
        if [frame.texture, frame.event, frame.metadata]
            .iter()
            .any(|&handle| handle as i64 <= 0)
        {
            error!("Invalid WGC shared handle data provided");
            return None;
        }
        let texture_handle = duplicate(frame.texture, "texture")?;
        let ready = duplicate(frame.event, "frame event")?;
        let metadata = duplicate(frame.metadata, "frame metadata")?;
        let open = || -> windows::core::Result<(ID3D11Texture2D, IDXGIKeyedMutex)> {
            let device: ID3D11Device1 = self.device.cast()?;
            let texture: ID3D11Texture2D =
                unsafe { device.OpenSharedResource1(borrow(&texture_handle)) }?;
            let mutex = texture.cast()?;
            Ok((texture, mutex))
        };
        let (texture, mutex) = match open() {
            Ok(opened) => opened,
            Err(e) => {
                error!("Failed to open shared texture from duplicated handle: {e}");
                return None;
            }
        };
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        if (description.Width, description.Height) != (frame.width, frame.height) {
            warn!(
                "Shared texture size mismatch (expected {}x{}, got {}x{})",
                frame.width, frame.height, description.Width, description.Height
            );
        }
        let view = match MetadataView::map(&metadata, false) {
            Ok(view) => view,
            Err(e) => {
                error!("Failed to map WGC frame metadata view: {e}");
                return None;
            }
        };
        Some(Frame {
            texture,
            mutex,
            texture_handle,
            ready,
            record: Arc::new(FrameRecord {
                view,
                generation: RECORD_GENERATION.fetch_add(1, Ordering::Relaxed) + 1,
            }),
        })
    }

    /// The ID and timestamp of a frame newer than the last one
    fn get_new_frame(&self, frame: &Frame) -> Option<(i64, i64)> {
        frame
            .record
            .view
            .read()
            .filter(|&(id, _)| id > self.last_frame_id)
    }

    /// The event is only a wakeup hint: the frame it was for may have been taken already
    fn wait_for_frame(&self, timeout: Duration, shared: &SharedState) -> Status {
        let Some(frame) = &self.frame else {
            return Status::Error;
        };
        let deadline = Instant::now() + timeout;
        loop {
            if shared.is_stopped() {
                return Status::Interrupted;
            }
            if self.get_new_frame(frame).is_some() {
                return Status::Ok;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && !timeout.is_zero() {
                return Status::Timeout;
            }
            let wait_ms = if timeout.is_zero() {
                0
            } else {
                (remaining.as_millis() as u32).max(1)
            };
            match unsafe { WaitForSingleObject(borrow(&frame.ready), wait_ms) } {
                WAIT_OBJECT_0 if !timeout.is_zero() => {}
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {
                    return if self.get_new_frame(frame).is_some() {
                        Status::Ok
                    } else {
                        Status::Timeout
                    };
                }
                _ => {
                    warn!(
                        "Frame-ready event wait failed ({}); forcing re-init",
                        unsafe { GetLastError() }.0
                    );
                    shared.request_reinit();
                    return Status::Reinit;
                }
            }
        }
    }

    /// Marks the frame as taken and drops wakeups, which are for it or earlier ones
    fn take_frame(&mut self, id: i64) {
        self.last_frame_id = id;
        if let Some(frame) = &self.frame {
            unsafe { WaitForSingleObject(borrow(&frame.ready), 0) };
        }
        self.frames += 1;
    }

    /// Success leaves the shared texture's keyed mutex locked
    fn lock_frame(&mut self, shared: &SharedState) -> Result<(ID3D11Texture2D, i64), Status> {
        let Some(frame) = &self.frame else {
            debug!("Capture restart request: source=wgc-ipc reason=missing-frame-resources");
            shared.request_reinit();
            return Err(Status::Reinit);
        };
        let wait_start = Instant::now();
        let result = acquire_mutex(&frame.mutex, 0, 3000);
        let mutex_wait_ms = get_ms(wait_start.elapsed());
        if result != S_OK {
            if result == HRESULT(WAIT_ABANDONED.0 as i32) {
                error!(
                    "Helper process abandoned the keyed mutex, implying it may have crashed or was forcefully terminated."
                );
                shared.should_swap_to_dxgi.store(false, Ordering::Release);
                let _ = unsafe { frame.mutex.ReleaseSync(0) };
            } else if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
                error!("Timed out waiting for keyed mutex; forcing re-init");
            } else {
                error!("Failed to acquire keyed mutex [{result}]; forcing re-init");
            }
            shared.request_reinit();
            return Err(Status::Reinit);
        }
        let Some((id, qpc)) = self.get_new_frame(frame) else {
            let _ = unsafe { frame.mutex.ReleaseSync(0) };
            return Err(Status::Timeout);
        };
        let texture = frame.texture.clone();
        self.take_frame(id);
        let slow = mutex_wait_ms > 1.0;
        self.slow_mutex_waits += u64::from(slow);
        if slow || self.is_sampled() {
            debug!(
                "WGC IPC lock timing: frame={} mutex_wait_ms={mutex_wait_ms:.3} frame_id={id} slow_mutex_waits={}",
                self.frames, self.slow_mutex_waits
            );
        }
        Ok((texture, qpc))
    }

    fn is_sampled(&self) -> bool {
        self.frames == 1 || self.frames.is_multiple_of(600)
    }

    fn acquire(
        &mut self,
        timeout: Duration,
        shared: &SharedState,
    ) -> Result<(ID3D11Texture2D, i64), Status> {
        let wait_start = Instant::now();
        let status = self.wait_for_frame(timeout, shared);
        let event_wait_ms = get_ms(wait_start.elapsed());
        if status != Status::Ok {
            return Err(status);
        }
        let locked = self.lock_frame(shared)?;
        let slow = event_wait_ms > 5.0 && timeout.is_zero();
        self.slow_event_waits += u64::from(slow);
        if slow || self.is_sampled() {
            debug!(
                "WGC IPC acquire timing: frame={} event_wait_ms={event_wait_ms:.3} frame_id={} slow_event_waits={} slow_mutex_waits={}",
                self.frames, self.last_frame_id, self.slow_event_waits, self.slow_mutex_waits
            );
        }
        Ok(locked)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.initialized.store(false, Ordering::Release);
        let capture = self.capture.get_mut().unwrap();
        capture.flush();
        capture.close_connection(&self.shared);
        capture.stop_helper();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_new(
    options: *const Options,
    display_name: *const c_char,
    device: *mut c_void,
) -> *mut Session {
    let Some(device) = (unsafe { ID3D11Device::from_raw_borrowed(&device) }) else {
        return ptr::null_mut();
    };
    let options = unsafe { *options };
    Box::into_raw(Box::new(Session {
        shared: Arc::new(SharedState {
            stop_requested: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            should_swap_to_dxgi: AtomicBool::new(false),
            should_reinit: AtomicBool::new(false),
            admission_fps: AtomicI32::new(options.get_target_fps().saturating_mul(2)),
            pipe: Mutex::new(None),
        }),
        capture: Mutex::new(Capture {
            options,
            display_name: unsafe { CStr::from_ptr(display_name) }
                .to_string_lossy()
                .into_owned(),
            device: device.clone(),
            helper: None,
            last_helper_stop: None,
            watcher: None,
            frame: None,
            last_frame_id: 0,
            cursor_visible: true,
            sent_cursor_visible: true,
            frames: 0,
            slow_event_waits: 0,
            slow_mutex_waits: 0,
        }),
    }))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_free(session: *mut Session) {
    drop(unsafe { Box::from_raw(session) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_get_state(session: &Session) -> State {
    let shared = &session.shared;
    State {
        stop_requested: shared.is_stopped(),
        initialized: shared.initialized.load(Ordering::Acquire),
        should_swap_to_dxgi: shared.should_swap_to_dxgi.load(Ordering::Acquire),
        should_reinit: shared.should_reinit.load(Ordering::Acquire),
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_request_stop(session: &Session) {
    session.shared.stop_requested.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_initialize(session: &Session, note: NoteAdapter) {
    let mut capture = session.capture.lock().unwrap();
    if !session.shared.is_stopped() && !session.shared.initialized.load(Ordering::Acquire) {
        capture.initialize(&session.shared, note);
    }
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_set_cursor_visible(session: &Session, visible: bool) -> bool {
    let mut capture = session.capture.lock().unwrap();
    let shared = &session.shared;
    capture.cursor_visible = visible;
    if shared.is_stopped() {
        return false;
    }
    if !shared.initialized.load(Ordering::Acquire) || capture.sent_cursor_visible == visible {
        return true;
    }
    if !shared.send_update(UPDATE_CURSOR_VISIBLE, visible.into()) {
        shared.should_reinit.store(true, Ordering::Release);
        return false;
    }
    capture.sent_cursor_visible = visible;
    true
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_set_admission_fps(session: &Session, fps: c_int) -> bool {
    session.shared.set_admission_fps(fps)
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_wait_for_frame(session: &Session, timeout_ms: u32) -> Status {
    session
        .capture
        .lock()
        .unwrap()
        .wait_for_frame(Duration::from_millis(timeout_ms.into()), &session.shared)
}

unsafe fn write_locked(
    locked: Result<(ID3D11Texture2D, i64), Status>,
    texture: *mut *mut c_void,
    qpc: *mut u64,
) -> Status {
    match locked {
        Ok((locked, frame_qpc)) => {
            unsafe {
                *texture = locked.into_raw();
                *qpc = frame_qpc as u64;
            }
            Status::Ok
        }
        Err(status) => status,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_lock_frame(
    session: &Session,
    texture: *mut *mut c_void,
    qpc: *mut u64,
) -> Status {
    let locked = session.capture.lock().unwrap().lock_frame(&session.shared);
    unsafe { write_locked(locked, texture, qpc) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_acquire(
    session: &Session,
    timeout_ms: u32,
    texture: *mut *mut c_void,
    qpc: *mut u64,
) -> Status {
    let timeout = Duration::from_millis(timeout_ms.into());
    let locked = session
        .capture
        .lock()
        .unwrap()
        .acquire(timeout, &session.shared);
    unsafe { write_locked(locked, texture, qpc) }
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_release_frame(session: &Session) {
    if let Some(frame) = &session.capture.lock().unwrap().frame
        && let Err(e) = unsafe { frame.mutex.ReleaseSync(0) }
    {
        warn!("Failed to release keyed mutex: {e}");
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_claim_frame(
    session: &Session,
    id: *mut u64,
    qpc: *mut u64,
) -> Status {
    let mut capture = session.capture.lock().unwrap();
    let Some(frame) = &capture.frame else {
        session.shared.request_reinit();
        return Status::Reinit;
    };
    let Some((frame_id, frame_qpc)) = capture.get_new_frame(frame) else {
        return Status::Timeout;
    };
    capture.take_frame(frame_id);
    unsafe {
        *id = frame_id as u64;
        *qpc = frame_qpc as u64;
    }
    Status::Ok
}

/// The texture, with a reference for the caller, and its handle, which stays the session's
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_get_texture(
    session: &Session,
    handle: *mut *mut c_void,
) -> *mut c_void {
    let capture = session.capture.lock().unwrap();
    let Some(frame) = &capture.frame else {
        return ptr::null_mut();
    };
    if !handle.is_null() {
        unsafe { *handle = frame.texture_handle.as_raw_handle() };
    }
    frame.texture.clone().into_raw()
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_get_record(session: &Session) -> *const FrameRecord {
    let capture = session.capture.lock().unwrap();
    capture
        .frame
        .as_ref()
        .map_or(ptr::null(), |frame| Arc::into_raw(frame.record.clone()))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_free_record(record: *const FrameRecord) {
    drop(unsafe { Arc::from_raw(record) });
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_get_record_generation(record: &FrameRecord) -> u64 {
    record.generation
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_ipc_read_record(
    record: &FrameRecord,
    id: *mut u64,
    qpc: *mut u64,
) -> bool {
    let Some((frame_id, frame_qpc)) = record.view.read() else {
        return false;
    };
    unsafe {
        *id = frame_id as u64;
        *qpc = frame_qpc as u64;
    }
    true
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_is_desktop_switch_recent() -> bool {
    LAST_DESKTOP_SWITCH
        .lock()
        .unwrap()
        .is_some_and(|switch| switch.elapsed() < Duration::from_secs(3))
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_note_desktop_switch() {
    *LAST_DESKTOP_SWITCH.lock().unwrap() = Some(Instant::now());
}

#[unsafe(no_mangle)]
extern "C" fn rust_ipc_is_secure_desktop() -> bool {
    helper_ipc::desktop::is_secure()
}
