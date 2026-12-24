//! The X screen through NVIDIA's NvFBC, which captures to CUDA memory

use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libloading::Library;
use log::{debug, error, info, warn};
use parking_lot::Mutex;

use super::{Capture, Config, Display, Frames, Geometry, Info, Status, run_at_rate};
use crate::video::linux::Content;
use crate::video::linux::cuda::{self, Primary};

type Handle = u64;

const VERSION: u32 = 1 << 8 | 7;
const ERR_MUST_RECREATE: i32 = 16;

const fn get_struct_version<T>(version: u32) -> u32 {
    size_of::<T>() as u32 | version << 16 | VERSION << 24
}

#[repr(C)]
struct CreateHandle {
    version: u32,
    private_data: *const u32,
    private_data_size: u32,
    has_own_context: i32,
    glx_context: *mut c_void,
    glx_config: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Box2d {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Size {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Output {
    id: u32,
    name: [c_char; 128],
    area: Box2d,
}

#[repr(C)]
struct GetStatus {
    version: u32,
    is_capture_possible: i32,
    is_capturing: i32,
    can_create_now: i32,
    screen_size: Size,
    has_randr: i32,
    outputs: [Output; 5],
    output_count: u32,
    nvfbc_version: u32,
    is_in_modeset: i32,
}

#[repr(C)]
#[derive(Clone, Default)]
struct CreateCaptureSession {
    version: u32,
    capture_type: u32,
    tracking_type: u32,
    output_id: u32,
    capture_box: Box2d,
    frame_size: Size,
    has_cursor: i32,
    disables_modeset_recovery: i32,
    rounds_frame_size: i32,
    sampling_rate_ms: u32,
    is_push_model: i32,
    allows_direct_capture: i32,
}

#[repr(C)]
struct SetUpCuda {
    version: u32,
    format: u32,
}

#[repr(C)]
#[derive(Default)]
struct FrameInfo {
    width: u32,
    height: u32,
    byte_size: u32,
    current_frame: u32,
    is_new: i32,
    timestamp_us: u64,
    missed_frames: u32,
    needed_post_processing: i32,
    is_direct_capture: i32,
}

#[repr(C)]
struct GrabCudaFrame {
    version: u32,
    flags: u32,
    device_pointer: *mut u64,
    info: *mut FrameInfo,
    timeout_ms: u32,
}

type VersionedCall = unsafe extern "C" fn(Handle, *mut u32) -> i32;

#[repr(C)]
struct Functions {
    version: u32,
    get_last_error: Option<unsafe extern "C" fn(Handle) -> *const c_char>,
    create_handle: Option<unsafe extern "C" fn(*mut Handle, *mut CreateHandle) -> i32>,
    destroy_handle: Option<VersionedCall>,
    get_status: Option<unsafe extern "C" fn(Handle, *mut GetStatus) -> i32>,
    create_capture_session: Option<unsafe extern "C" fn(Handle, *mut CreateCaptureSession) -> i32>,
    destroy_capture_session: Option<VersionedCall>,
    system_memory: [*mut c_void; 2],
    set_up_cuda: Option<unsafe extern "C" fn(Handle, *mut SetUpCuda) -> i32>,
    grab_cuda_frame: Option<unsafe extern "C" fn(Handle, *mut GrabCudaFrame) -> i32>,
    retired: [*mut c_void; 3],
    bind_context: Option<VersionedCall>,
    release_context: Option<VersionedCall>,
    retired_later: [*mut c_void; 4],
    opengl: [*mut c_void; 2],
}

struct Api {
    get_last_error: unsafe extern "C" fn(Handle) -> *const c_char,
    create_handle: unsafe extern "C" fn(*mut Handle, *mut CreateHandle) -> i32,
    destroy_handle: VersionedCall,
    get_status: unsafe extern "C" fn(Handle, *mut GetStatus) -> i32,
    create_capture_session: unsafe extern "C" fn(Handle, *mut CreateCaptureSession) -> i32,
    destroy_capture_session: VersionedCall,
    set_up_cuda: unsafe extern "C" fn(Handle, *mut SetUpCuda) -> i32,
    grab_cuda_frame: unsafe extern "C" fn(Handle, *mut GrabCudaFrame) -> i32,
    bind_context: VersionedCall,
    release_context: VersionedCall,
    _library: Library,
}

impl Api {
    fn load() -> Option<Self> {
        let library = ["libnvidia-fbc.so.1", "libnvidia-fbc.so"]
            .into_iter()
            .find_map(|name| unsafe { Library::new(name) }.ok())?;
        let mut functions = unsafe { std::mem::zeroed::<Functions>() };
        functions.version = VERSION;
        let status = unsafe {
            let create: libloading::Symbol<unsafe extern "C" fn(*mut Functions) -> i32> = (library
                .get(b"NvFBCCreateInstance\0"))
            .inspect_err(|e| error!("Couldn't load NvFBC: {e}"))
            .ok()?;
            create(&mut functions)
        };
        if status != 0 {
            error!("Unable to create NvFBC instance");
            return None;
        }
        Some(Self {
            get_last_error: functions.get_last_error?,
            create_handle: functions.create_handle?,
            destroy_handle: functions.destroy_handle?,
            get_status: functions.get_status?,
            create_capture_session: functions.create_capture_session?,
            destroy_capture_session: functions.destroy_capture_session?,
            set_up_cuda: functions.set_up_cuda?,
            grab_cuda_frame: functions.grab_cuda_frame?,
            bind_context: functions.bind_context?,
            release_context: functions.release_context?,
            _library: library,
        })
    }

    /// Tried again after a failure
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Api> = OnceLock::new();
        static LOADING: Mutex<()> = Mutex::new(());
        let _loading = LOADING.lock();
        if API.get().is_none() {
            let _ = API.set(Self::load()?);
        }
        API.get()
    }
}

struct Session {
    api: &'static Api,
    handle: Handle,
    is_capturing: bool,
}

impl Session {
    fn new() -> Option<Self> {
        // Lets consumer GPUs use NvFBC, from
        // https://github.com/keylase/nvidia-patch/blob/3193b4b1cea91527bf09ea9b8db5aade6a3f3c0a/win/nvfbcwrp/nvfbcwrp_main.cpp#L23-L25
        const PRIVATE_DATA: [u32; 4] = [0xaef5_7ac5, 0x401d_1a39, 0x1b85_6bbe, 0x9ed0_ceba];

        let mut session = Self {
            api: Api::get()?,
            handle: 0,
            is_capturing: false,
        };
        let mut params = CreateHandle {
            version: get_struct_version::<CreateHandle>(2),
            private_data: PRIVATE_DATA.as_ptr(),
            private_data_size: size_of_val(&PRIVATE_DATA) as u32,
            has_own_context: 0,
            glx_context: ptr::null_mut(),
            glx_config: ptr::null_mut(),
        };
        let result = unsafe { (session.api.create_handle)(&mut session.handle, &mut params) };
        if result != 0 {
            session.log_error("Failed to create session");
            // Nothing to destroy
            std::mem::forget(session);
            return None;
        }
        Some(session)
    }

    fn log_error(&self, message: &str) {
        let text = unsafe { (self.api.get_last_error)(self.handle) };
        let text = if text.is_null() {
            c"unknown error"
        } else {
            unsafe { CStr::from_ptr(text) }
        };
        error!("NvFBC: {message}: {}", text.to_string_lossy());
    }

    fn check(&self, result: i32, message: &str) -> bool {
        if result != 0 {
            self.log_error(message);
        }
        result == 0
    }

    fn call(&self, function: VersionedCall, message: &str) -> bool {
        let mut version = get_struct_version::<u32>(1);
        let result = unsafe { function(self.handle, &mut version) };
        self.check(result, message)
    }

    /// Makes it usable on this thread until the returned value is dropped
    fn bind(&self) -> Bound<'_> {
        self.call(self.api.bind_context, "couldn't bind to this thread");
        Bound(self)
    }

    fn get_status(&self) -> Option<GetStatus> {
        let mut status = unsafe { std::mem::zeroed::<GetStatus>() };
        status.version = get_struct_version::<GetStatus>(2);
        let result = unsafe { (self.api.get_status)(self.handle, &mut status) };
        self.check(result, "failed to get the status")
            .then_some(status)
    }

    fn start(&mut self, params: &mut CreateCaptureSession) -> bool {
        const BGRA: u32 = 5;

        let result = unsafe { (self.api.create_capture_session)(self.handle, params) };
        if !self.check(result, "failed to start the capture") {
            return false;
        }
        self.is_capturing = true;
        let mut params = SetUpCuda {
            version: get_struct_version::<SetUpCuda>(1),
            format: BGRA,
        };
        let result = unsafe { (self.api.set_up_cuda)(self.handle, &mut params) };
        self.check(result, "failed to set up CUDA")
    }

    fn stop(&mut self) -> bool {
        if self.is_capturing {
            self.is_capturing = !self.call(
                self.api.destroy_capture_session,
                "couldn't destroy the capture",
            );
        }
        !self.is_capturing
    }

    /// The newest frame, valid until the next call
    fn grab(&self, timeout_ms: u32) -> Result<(u64, FrameInfo), Status> {
        const NO_WAIT: u32 = 1;

        let (mut pointer, mut info) = (0, FrameInfo::default());
        let mut params = GrabCudaFrame {
            version: get_struct_version::<GrabCudaFrame>(2),
            flags: NO_WAIT,
            device_pointer: &mut pointer,
            info: &mut info,
            timeout_ms,
        };
        match unsafe { (self.api.grab_cuda_frame)(self.handle, &mut params) } {
            0 => Ok((pointer, info)),
            ERR_MUST_RECREATE => Err(Status::Reinit),
            _ => {
                self.log_error("couldn't capture");
                Err(Status::Error)
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        self.call(self.api.bind_context, "couldn't bind to this thread");
        self.call(self.api.destroy_handle, "couldn't destroy the session");
    }
}

struct Bound<'a>(&'a Session);

impl Drop for Bound<'_> {
    fn drop(&mut self) {
        self.0.call(
            self.0.api.release_context,
            "couldn't unbind from this thread",
        );
    }
}

struct NvFbc {
    primary: Arc<Primary>,
    /// Taken by the only run
    session: Mutex<Option<Session>>,
    params: CreateCaptureSession,
    interval: Duration,
}

impl NvFbc {
    /// Captures with or without the cursor from now on
    fn restart(
        session: &mut Session,
        params: &mut CreateCaptureSession,
        has_cursor: bool,
    ) -> Result<(), Status> {
        if !session.stop() {
            return Err(Status::Error);
        }
        params.has_cursor = has_cursor.into();
        params.is_push_model = (!has_cursor).into();
        params.allows_direct_capture = (!has_cursor).into();
        if !session.start(params) {
            return Err(Status::Error);
        }
        if has_cursor {
            return Ok(());
        }
        // Direct Capture may fail the first few times, even if it's possible
        for attempt in 0..3 {
            if session.grab(0)?.1.is_direct_capture != 0 {
                return Ok(());
            }
            debug!("Direct capture failed attempt [{attempt}]");
        }
        debug!("Direct capture failed, trying the extra copy method");
        params.is_push_model = 0;
        params.allows_direct_capture = 0;
        if session.stop() && session.start(params) {
            Ok(())
        } else {
            Err(Status::Error)
        }
    }
}

impl Capture for NvFbc {
    fn run(&self, frames: &Frames) -> Status {
        // Setting NvFBC up fails unless this thread made a CUDA texture before, and pulling an
        // image does that
        let Some(_entered) = self.primary.enter() else {
            return Status::Error;
        };
        if !frames.pull() {
            return Status::Interrupted;
        }
        let Some(mut session) = self.session.lock().take() else {
            return Status::Reinit;
        };
        session.call(session.api.bind_context, "couldn't bind to this thread");
        let mut params = self.params.clone();
        let mut has_cursor = None;
        run_at_rate(self.interval, frames, || {
            let wants_cursor = frames.has_cursor();
            if has_cursor != Some(wants_cursor) {
                if let Err(status) = Self::restart(&mut session, &mut params, wants_cursor) {
                    return status;
                }
                has_cursor = Some(wants_cursor);
            }
            let pointer = match session.grab(150) {
                Ok((pointer, _)) => pointer,
                Err(status) => return status,
            };
            if !frames.pull() {
                return Status::Interrupted;
            }
            frames.fill(0, 0, |image| match &image.content {
                Content::Cuda(texture) if texture.copy_from_device(pointer).is_some() => Status::Ok,
                _ => Status::Error,
            })
        })
    }
}

fn is_supported() -> bool {
    cuda::IS_AVAILABLE && cuda::get_api().is_some() && Api::get().is_some()
}

pub(super) fn get_names() -> Vec<String> {
    if !is_supported() {
        return Vec::new();
    }
    let Some(status) = Session::new().and_then(|session| session.get_status()) else {
        return Vec::new();
    };
    if status.is_capture_possible == 0 {
        error!("NVidia driver doesn't support NvFBC screencasting");
    }
    let Size { width, height } = status.screen_size;
    info!("Found [{}] outputs", status.output_count);
    info!("Virtual Desktop: {width}x{height}");
    info!("XrandR: {}", status.has_randr != 0);
    (status.outputs.iter().take(status.output_count as usize))
        .enumerate()
        .map(|(index, output)| {
            let Box2d {
                x,
                y,
                width,
                height,
            } = output.area;
            let name = unsafe { CStr::from_ptr(output.name.as_ptr()) }.to_string_lossy();
            info!(
                "-- Output {} [{name}]: resolution {width}x{height}, offset {x}x{y}",
                output.id
            );
            index.to_string()
        })
        .collect()
}

pub(super) fn open(config: &Config) -> Option<Display> {
    const SHARED_CUDA: u32 = 1;
    const TRACK_OUTPUT: u32 = 1;
    const TRACK_SCREEN: u32 = 2;

    let interval = config.get_interval()?;
    if !is_supported() {
        return None;
    }
    let session = Session::new()?;
    let status = {
        let _bound = session.bind();
        session.get_status()?
    };
    let outputs = &status.outputs[..(status.output_count as usize).min(status.outputs.len())];
    let name = &config.display_name;
    let mut output = None;
    if !name.is_empty() {
        if status.has_randr == 0 {
            warn!("XrandR not available, streaming entire virtual desktop");
        } else {
            output = name.parse().ok().and_then(|id: usize| outputs.get(id));
            if output.is_none() {
                warn!(
                    "Can't stream monitor [{name}], there are [{}], defaulting to virtual desktop",
                    outputs.len()
                );
            }
        }
    }
    let area = output.map_or(
        Box2d {
            width: status.screen_size.width,
            height: status.screen_size.height,
            ..Box2d::default()
        },
        |output| output.area,
    );
    Some(Display {
        info: Info {
            geometry: Geometry {
                width: area.width as i32,
                height: area.height as i32,
                offset_x: area.x as i32,
                offset_y: area.y as i32,
                env_width: status.screen_size.width as i32,
                env_height: status.screen_size.height as i32,
                ..Geometry::default()
            },
            ..Info::default()
        },
        source: Box::new(NvFbc {
            primary: Primary::retain_first()?,
            session: Mutex::new(Some(session)),
            params: CreateCaptureSession {
                version: get_struct_version::<CreateCaptureSession>(6),
                capture_type: SHARED_CUDA,
                tracking_type: if output.is_some() {
                    TRACK_OUTPUT
                } else {
                    TRACK_SCREEN
                },
                output_id: output.map_or(0, |output| output.id),
                disables_modeset_recovery: 1,
                sampling_rate_ms: interval.as_millis() as u32,
                ..CreateCaptureSession::default()
            },
            interval,
        }),
    })
}
