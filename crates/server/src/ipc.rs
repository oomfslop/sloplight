//! The server's end of the Windows Graphics Capture helper: its process, control pipe and shared
//! frame

use std::ffi::c_void;
use std::os::windows::io::OwnedHandle;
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

use crate::video::backend::{CaptureEnd, StreamConfig};
use crate::win::{self, borrow, own};
use crate::win_capture::{self, image::Surface};
use crate::{dhhost, settings, spawn};

/// What the helper captures
struct Options {
    target_fps: i32,
    is_ten_bit: bool,
    needs_sdr: bool,
    is_vrr_low_latency: bool,
    has_advanced_color: bool,
}

static LAST_DESKTOP_SWITCH: Mutex<Option<Instant>> = Mutex::new(None);
static RECORD_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Which helper frame the shared texture holds. A reader holding its keyed mutex gets the ID and
/// timestamp of exactly the pixels it is about to read. Images still queued for an encoder keep
/// it across a session reinit.
pub struct FrameRecord {
    view: MetadataView,
    /// A restarted helper starts its frame IDs again
    pub generation: u64,
}

impl FrameRecord {
    /// The ID and timestamp, None if the helper ended while it wrote them
    pub fn read(&self) -> Option<(i64, i64)> {
        self.view.read()
    }
}

/// What other threads than the capture's use of a session
pub struct SharedState {
    stop_requested: AtomicBool,
    initialized: AtomicBool,
    should_swap_to_dxgi: AtomicBool,
    should_reinit: AtomicBool,
    /// Kept across helper restarts
    admission_fps: AtomicI32,
    pipe: Mutex<Option<Arc<Pipe>>>,
}

impl SharedState {
    /// Ends all waits, for good
    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
    }

    fn is_stopped(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn request_reinit(&self) {
        self.should_reinit.store(true, Ordering::Release);
        self.initialized.store(false, Ordering::Release);
    }

    fn note_desktop_switch(&self) {
        note_desktop_switch();
        info!(
            "WGC helper reported a desktop switch; forcing capture reinit and preferring DXGI fallback"
        );
        self.should_swap_to_dxgi.store(true, Ordering::Release);
    }

    fn send_update(&self, kind: u32, value: i32) -> bool {
        let pipe = self.pipe.lock().unwrap().clone();
        pipe.is_some_and(|pipe| pipe.send(Update { kind, value }.as_bytes(), 5000))
    }

    pub fn set_admission_fps(&self, fps: i32) -> bool {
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

/// The frame the helper draws into
struct Frame {
    surface: Arc<Surface>,
    ready: OwnedHandle,
    record: Arc<FrameRecord>,
}

pub struct Session {
    shared: Arc<SharedState>,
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
    slow_mutex_waits: u64,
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

/// A desktop switch makes duplication the better capture for a while
pub fn is_desktop_switch_recent() -> bool {
    LAST_DESKTOP_SWITCH
        .lock()
        .unwrap()
        .is_some_and(|switch| switch.elapsed() < Duration::from_secs(3))
}

pub fn note_desktop_switch() {
    *LAST_DESKTOP_SWITCH.lock().unwrap() = Some(Instant::now());
}

impl Session {
    /// Starts nothing yet. `needs_sdr` is for uses that only take SDR formats.
    pub fn new(
        config: &StreamConfig,
        display_name: &str,
        device: &ID3D11Device,
        has_advanced_color: bool,
        needs_sdr: bool,
    ) -> Self {
        let target_fps = match config {
            StreamConfig { framerate: 1.., .. } => config.framerate,
            StreamConfig {
                framerate_x100: 1..,
                ..
            } => (config.framerate_x100.saturating_add(50) / 100).max(1),
            _ => 60,
        };
        Self {
            shared: Arc::new(SharedState {
                stop_requested: AtomicBool::new(false),
                initialized: AtomicBool::new(false),
                should_swap_to_dxgi: AtomicBool::new(false),
                should_reinit: AtomicBool::new(false),
                admission_fps: AtomicI32::new(target_fps.saturating_mul(2)),
                pipe: Mutex::new(None),
            }),
            options: Options {
                target_fps,
                // 10-bit SDR needs no FP16 capture
                is_ten_bit: config.is_ten_bit && !config.prefers_ten_bit_sdr && !config.forces_sdr,
                needs_sdr,
                is_vrr_low_latency: config.is_vrr_low_latency,
                has_advanced_color,
            },
            display_name: display_name.to_owned(),
            device: device.clone(),
            helper: None,
            last_helper_stop: None,
            watcher: None,
            frame: None,
            last_frame_id: 0,
            cursor_visible: true,
            sent_cursor_visible: true,
            frames: 0,
            slow_mutex_waits: 0,
        }
    }

    pub fn get_shared_state(&self) -> &Arc<SharedState> {
        &self.shared
    }

    /// Makes sure the helper runs and takes the cursor's visibility
    pub fn prepare(&mut self, is_cursor_visible: bool) -> Result<(), CaptureEnd> {
        let shared = self.shared.clone();
        if shared.is_stopped() {
            return Err(CaptureEnd::Stopped);
        }
        if shared.should_swap_to_dxgi.load(Ordering::Acquire) {
            debug!("Capture restart request: source=wgc reason=dxgi-fallback");
            return Err(CaptureEnd::Reinit);
        }
        if shared.should_reinit.load(Ordering::Acquire) {
            debug!("Capture restart request: source=wgc reason=ipc-reinit-flag");
            return Err(CaptureEnd::Reinit);
        }
        self.cursor_visible = is_cursor_visible;
        if !shared.initialized.load(Ordering::Acquire) {
            self.initialize();
            if shared.is_stopped() {
                return Err(CaptureEnd::Stopped);
            }
            if !shared.initialized.load(Ordering::Acquire) {
                warn!("WGC IPC helper failed to initialize; requesting capture reinit.");
                return Err(CaptureEnd::Reinit);
            }
        } else if self.sent_cursor_visible != is_cursor_visible {
            if !shared.send_update(UPDATE_CURSOR_VISIBLE, is_cursor_visible.into()) {
                shared.should_reinit.store(true, Ordering::Release);
                return Err(CaptureEnd::Reinit);
            }
            self.sent_cursor_visible = is_cursor_visible;
        }
        Ok(())
    }

    /// The texture the helper draws all frames into, and what tells which one it holds
    pub fn get_frame(&self) -> Option<(&Arc<Surface>, &Arc<FrameRecord>)> {
        self.frame
            .as_ref()
            .map(|frame| (&frame.surface, &frame.record))
    }

    fn flush(&self) {
        if let Ok(context) = unsafe { self.device.GetImmediateContext() } {
            unsafe { context.Flush() };
        }
    }

    fn close_connection(&mut self) {
        let pipe = self.shared.pipe.lock().unwrap().take();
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
        if options.needs_sdr {
            flags |= FLAG_FORCE_SDR;
        }
        if !self.cursor_visible {
            flags |= FLAG_HIDE_CURSOR;
        }
        let mut config = Config {
            dynamic_range: options.is_ten_bit.into(),
            advanced_color: options.has_advanced_color.into(),
            log_level: settings::get().sunshine.min_log_level,
            // A longer interval than 1 ms makes WGC's frames uneven
            min_update_interval: 10_000,
            target_fps: options.target_fps,
            initial_buffers: 1,
            // VRR trades burst resilience for latency
            max_buffers: if options.is_vrr_low_latency { 1 } else { 2 },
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

    fn initialize(&mut self) {
        let shared = self.shared.clone();
        self.close_connection();
        self.last_frame_id = 0;
        shared.should_reinit.store(false, Ordering::Release);
        shared.should_swap_to_dxgi.store(false, Ordering::Release);
        // Overlapping helpers and rapid restarts destabilize NVIDIA's driver
        self.stop_helper();
        if let Some(stopped) = self.last_helper_stop {
            sleep(Duration::from_millis(200).saturating_sub(stopped.elapsed()));
        }
        self.flush();
        if self.start(&shared).is_none() {
            self.close_connection();
            self.stop_helper();
        }
    }

    fn start(&mut self, shared: &Arc<SharedState>) -> Option<()> {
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
            win_capture::note_wgc_adapter(luid.into(), &self.display_name);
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
            surface: Arc::new(Surface {
                texture,
                mutex,
                target: None,
                handle: texture_handle,
                format: description.Format,
            }),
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

    /// Whether a new one came in time. The event is only a wakeup hint: the frame it was for may
    /// have been taken already.
    pub fn wait_for_frame(&mut self, timeout: Duration) -> Result<bool, CaptureEnd> {
        let deadline = Instant::now() + timeout;
        let Some(frame) = &self.frame else {
            return Err(CaptureEnd::Failed);
        };
        loop {
            if self.shared.is_stopped() {
                return Err(CaptureEnd::Stopped);
            }
            if self.get_new_frame(frame).is_some() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && !timeout.is_zero() {
                return Ok(false);
            }
            let wait_ms = if timeout.is_zero() {
                0
            } else {
                (remaining.as_millis() as u32).max(1)
            };
            match unsafe { WaitForSingleObject(borrow(&frame.ready), wait_ms) } {
                WAIT_OBJECT_0 if !timeout.is_zero() => {}
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {
                    if self.get_new_frame(frame).is_none() {
                        return Ok(false);
                    }
                    break;
                }
                _ => {
                    warn!(
                        "Frame-ready event wait failed ({}); forcing re-init",
                        unsafe { GetLastError() }.0
                    );
                    self.shared.request_reinit();
                    return Err(CaptureEnd::Reinit);
                }
            }
        }
        Ok(true)
    }

    /// Marks the frame as taken and drops wakeups, which are for it or earlier ones
    fn take_frame(&mut self, id: i64) {
        self.last_frame_id = id;
        if let Some(frame) = &self.frame {
            unsafe { WaitForSingleObject(borrow(&frame.ready), 0) };
        }
        self.frames += 1;
    }

    /// Passes the frame that came to `read` and gives its timestamp, None if there is none.
    /// The helper can't draw meanwhile.
    pub fn read_frame(
        &mut self,
        read: impl FnOnce(&ID3D11Texture2D),
    ) -> Result<Option<i64>, CaptureEnd> {
        let Some(frame) = &self.frame else {
            debug!("Capture restart request: source=wgc-ipc reason=missing-frame-resources");
            self.shared.request_reinit();
            return Err(CaptureEnd::Reinit);
        };
        let mutex = &frame.surface.mutex;
        let wait_start = Instant::now();
        let result = acquire_mutex(mutex, 0, 3000);
        let mutex_wait_ms = get_ms(wait_start.elapsed());
        if result != S_OK {
            if result == HRESULT(WAIT_ABANDONED.0 as i32) {
                error!(
                    "Helper process abandoned the keyed mutex, implying it may have crashed or was forcefully terminated."
                );
                self.shared
                    .should_swap_to_dxgi
                    .store(false, Ordering::Release);
                let _ = unsafe { mutex.ReleaseSync(0) };
            } else if result == HRESULT(WAIT_TIMEOUT.0 as i32) {
                error!("Timed out waiting for keyed mutex; forcing re-init");
            } else {
                error!("Failed to acquire keyed mutex [{result}]; forcing re-init");
            }
            self.shared.request_reinit();
            return Err(CaptureEnd::Reinit);
        }
        let new = self.get_new_frame(frame);
        if new.is_some() {
            read(&frame.surface.texture);
        }
        if let Err(e) = unsafe { mutex.ReleaseSync(0) } {
            warn!("Failed to release keyed mutex: {e}");
        }
        let Some((id, qpc)) = new else {
            return Ok(None);
        };
        self.take_frame(id);
        let slow = mutex_wait_ms > 1.0;
        self.slow_mutex_waits += u64::from(slow);
        if slow || self.frames == 1 || self.frames.is_multiple_of(600) {
            debug!(
                "WGC IPC lock timing: frame={} mutex_wait_ms={mutex_wait_ms:.3} frame_id={id} slow_mutex_waits={}",
                self.frames, self.slow_mutex_waits
            );
        }
        Ok(Some(qpc))
    }

    /// The ID and timestamp of the frame that came, to be read from the texture later, None if
    /// there is none. The helper may have drawn a newer one by then.
    pub fn claim_frame(&mut self) -> Result<Option<(i64, i64)>, CaptureEnd> {
        let Some(frame) = &self.frame else {
            self.shared.request_reinit();
            return Err(CaptureEnd::Reinit);
        };
        let Some((id, qpc)) = self.get_new_frame(frame) else {
            return Ok(None);
        };
        self.take_frame(id);
        Ok(Some((id, qpc)))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.initialized.store(false, Ordering::Release);
        self.flush();
        self.close_connection();
        self.stop_helper();
    }
}
