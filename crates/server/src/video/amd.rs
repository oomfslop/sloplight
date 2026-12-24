//! Keeps AMD's driver from taking the server down. A call into it can hang forever, so sessions
//! are made and destroyed on threads that are given up after a while, one at a time.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use log::{error, info, warn};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::Interface as _;

use super::avcodec::AvcodecSession;
use super::backend::{AmfInput, AvcodecInput, Color, Display, HdrMetadata, VideoFormat};
use super::capture::TEARDOWN;
use super::encoder::Encoder;
use super::ffmpeg::{Buffer, describe_error, sys};
use super::request::Request;
use super::session::{AmdSession, Error, Input, Session, SessionInput, run_with_timeout};
use crate::amf::{self, Failure};
use crate::settings;

/// How long the driver may take to destroy a session
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the last probe failed to make the native encoder for a reason that can pass, so that
/// streams try it again
pub static RETRIES_NATIVE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct GateState {
    /// A call never returned: the driver must not be entered again until the process restarts
    is_quarantined: bool,
    is_initializing: bool,
    /// These go before initializations
    waiting_teardowns: u32,
    teardowns: u32,
}

/// Lets one session at a time into the driver
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

enum Admission {
    Granted,
    Quarantined,
    /// Another session still used the driver at the deadline
    Busy,
}

static GATE: Gate = Gate {
    state: Mutex::new(GateState {
        is_quarantined: false,
        is_initializing: false,
        waiting_teardowns: 0,
        teardowns: 0,
    }),
    changed: Condvar::new(),
};

pub fn is_quarantined() -> bool {
    GATE.state.lock().is_quarantined
}

impl Gate {
    fn update<R>(&self, change: impl FnOnce(&mut GateState) -> R) -> R {
        let result = change(&mut self.state.lock());
        self.changed.notify_all();
        result
    }

    /// Waits until no other session uses the driver, for up to a second, and leaves the driver
    /// another one
    fn begin_initialization(
        &self,
        kind: &str,
        deadline: Instant,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let gate_deadline = deadline.min(Instant::now() + Duration::from_secs(1));
        let mut state = self.state.lock();
        loop {
            if state.is_quarantined {
                error!(
                    "AMF: the runtime is quarantined after a watchdog timeout; refusing to re-enter the AMD runtime"
                );
                return Err(Error::Amd(Failure::DeviceOrCapture));
            }
            if is_cancelled() {
                return Err(Error::Cancelled);
            }
            if !state.is_initializing && state.waiting_teardowns == 0 && state.teardowns == 0 {
                break;
            }
            let now = Instant::now();
            if now >= gate_deadline {
                warn!(
                    "AMF: {kind} initialization could not acquire the AMD runtime fence before the session deadline"
                );
                return Err(Error::Busy);
            }
            let poll = Duration::from_millis(50).min(gate_deadline - now);
            self.changed.wait_for(&mut state, poll);
        }
        if deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(1) {
            warn!(
                "AMF: {kind} initialization skipped because gate contention left less than one second of vendor budget"
            );
            return Err(Error::Busy);
        }
        state.is_initializing = true;
        Ok(())
    }

    fn begin_teardown(&self, deadline: Instant) -> Admission {
        let mut state = self.state.lock();
        state.waiting_teardowns += 1;
        self.changed.wait_while_until(
            &mut state,
            |state| !state.is_quarantined && (state.is_initializing || state.teardowns != 0),
            deadline,
        );
        state.waiting_teardowns -= 1;
        let admission = if state.is_quarantined {
            Admission::Quarantined
        } else if state.is_initializing || state.teardowns != 0 {
            Admission::Busy
        } else {
            state.teardowns += 1;
            Admission::Granted
        };
        drop(state);
        self.changed.notify_all();
        admission
    }

    fn end_teardown(&self, is_complete: bool) {
        self.update(|state| {
            if is_complete {
                state.teardowns -= 1;
            } else {
                state.is_quarantined = true;
            }
        });
    }
}

struct Handover<T> {
    result: Option<T>,
    /// False if the result came too late
    is_accepted: Option<bool>,
}

/// Runs the work on a thread, which also drops a result that comes too late: that enters the
/// driver as well. The initialization has to have begun, and ends with the thread.
fn initialize<T: Send + 'static>(
    kind: &str,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Error> {
    struct EndGuard;
    impl Drop for EndGuard {
        fn drop(&mut self) {
            GATE.update(|state| state.is_initializing = false);
        }
    }
    let end = EndGuard;
    let handover = Arc::new((
        Mutex::new(Handover {
            result: None,
            is_accepted: None,
        }),
        Condvar::new(),
    ));
    let worker = {
        let handover = handover.clone();
        thread::Builder::new()
            .name("amf-init".into())
            .spawn(move || {
                let _end = end;
                let result = work();
                let (state, changed) = &*handover;
                let mut state = state.lock();
                state.result = Some(result);
                changed.notify_all();
                changed.wait_while(&mut state, |state| state.is_accepted.is_none());
                let late = state.result.take();
                drop(state);
                drop(late);
            })
    };
    let worker = match worker {
        Ok(worker) => worker,
        Err(e) => {
            error!("AMF: could not start {kind} initialization worker: {e}");
            return Err(Error::Amd(Failure::DeviceOrCapture));
        }
    };
    let (state, changed) = &*handover;
    let mut state = state.lock();
    loop {
        let was_cancelled = is_cancelled();
        if was_cancelled || Instant::now() >= deadline {
            state.is_accepted = Some(false);
            drop(state);
            changed.notify_all();
            if was_cancelled {
                info!(
                    "AMF: {kind} initialization cancelled; worker will reap ownership without quarantining AMD"
                );
                return Err(Error::Cancelled);
            }
            GATE.update(|state| state.is_quarantined = true);
            error!(
                "AMF: {kind} initialization exceeded the vendor deadline; worker will reap ownership"
            );
            return Err(Error::Amd(Failure::DeviceOrCapture));
        }
        if let Some(result) = state.result.take() {
            state.is_accepted = Some(true);
            drop(state);
            changed.notify_all();
            let _ = worker.join();
            return result.map_err(Error::Amd);
        }
        if worker.is_finished() {
            error!("AMF: {kind} initialization panicked");
            return Err(Error::Amd(Failure::DeviceOrCapture));
        }
        changed.wait_for(&mut state, Duration::from_millis(50));
    }
}

/// Makes the session of a native input
pub fn create_native(
    mut input: Box<dyn AmfInput>,
    hdr_metadata: Option<HdrMetadata>,
    is_hdr: bool,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<AmdSession, Error> {
    GATE.begin_initialization("native", deadline, is_cancelled)?;
    if is_hdr && hdr_metadata.is_none() {
        warn!("AMF: no resolved HDR metadata is available for the native bitstream");
    }
    let input = initialize("native encoder", deadline, is_cancelled, move || {
        input.initialize()?;
        if let Some(metadata) = &hdr_metadata
            && !input.get_encoder().set_hdr_metadata(Some(&metadata.into()))
        {
            warn!("AMF: HDR stream will continue without mastering metadata");
        }
        Ok(input)
    })?;
    Ok(AmdSession::new(input))
}

/// Makes a session of FFmpeg's encoder, in the colors of the native one if that was tried
pub fn create_ffmpeg(
    display: &dyn Display,
    request: &Request,
    native: Option<(Color, Option<HdrMetadata>)>,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(AvcodecSession, Option<HdrMetadata>), Error> {
    GATE.begin_initialization("FFmpeg", deadline, is_cancelled)?;
    let prepared = SessionInput::new(display, Encoder::AmdFfmpeg, request);
    let Some(SessionInput {
        input: Input::Avcodec(mut input),
        mut color,
        mut hdr_metadata,
    }) = prepared
    else {
        GATE.update(|state| state.is_initializing = false);
        return Err(Error::Amd(Failure::DeviceOrCapture));
    };
    if let Some(native) = native {
        color = native.0;
        hdr_metadata = native.1.or(hdr_metadata);
    }
    let geometry = display.get_geometry();
    let request = request.clone();
    let session = initialize("FFmpeg", deadline, is_cancelled, move || {
        let codec = Encoder::AmdFfmpeg.get_codec(request.stream.format);
        if let AvcodecInput::Gpu(converter) = &input
            && !converter.is_codec_supported(codec, &request.stream)
        {
            return Err(Failure::UnsupportedFormat);
        }
        if !input.initialize(Encoder::AmdFfmpeg) {
            return Err(Failure::EncoderInit);
        }
        AvcodecSession::new(
            None,
            Encoder::AmdFfmpeg,
            &request,
            (geometry.width, geometry.height),
            input,
            color,
            hdr_metadata.as_ref(),
        )
        .ok_or(Failure::EncoderInit)
    })?;
    Ok((session, hdr_metadata))
}

/// Which AMD encoder a stream uses. After the native one failed to start, FFmpeg's is tried once
/// if it can encode the same; the next stream tries the native one again.
#[derive(Default)]
pub struct Fallback {
    uses_ffmpeg: bool,
    has_failed: bool,
}

pub struct Started {
    pub session: Session,
    pub encoder: Encoder,
    pub hdr_metadata: Option<HdrMetadata>,
}

impl Fallback {
    /// A failure other than being cancelled or busy ends the stream
    pub fn start(
        &mut self,
        display: &dyn Display,
        encoder: Encoder,
        request: &Request,
        deadline: Instant,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Started, Error> {
        self.uses_ffmpeg |= encoder == Encoder::AmdFfmpeg;
        let mut native = None;
        let mut result = if self.has_failed {
            Err(Error::Amd(Failure::EncoderInit))
        } else if self.uses_ffmpeg {
            Self::start_ffmpeg(display, request, None, is_cancelled)
        } else {
            Self::start_native(display, request, deadline, is_cancelled, &mut native)
        };
        if let Err(Error::Amd(Failure::EncoderCreate | Failure::EncoderInit)) = result
            && !self.uses_ffmpeg
        {
            error!("AMF: native encoder creation/initialization failed after completed cleanup");
            if can_ffmpeg_replace_native(request) {
                self.uses_ffmpeg = true;
                warn!(
                    "AMF: automatic native initialization failed; trying amdvce_ffmpeg once for this stream with the same codec/depth/chroma/HDR. The next stream will retry native AMF"
                );
                result = Self::start_ffmpeg(display, request, native, is_cancelled);
                self.has_failed = matches!(result, Err(Error::Amd(_)));
            }
        }
        if let Err(Error::Amd(failure)) = &result {
            error!(
                "AMF: stream initialization failed (stage={}, implementation={}); ending stream without changing negotiated format",
                if is_quarantined() {
                    "unsafe runtime"
                } else {
                    failure.get_name()
                },
                if self.uses_ffmpeg {
                    Encoder::AmdFfmpeg.get_name()
                } else {
                    Encoder::Amd.get_name()
                }
            );
        }
        result
    }

    fn start_native(
        display: &dyn Display,
        request: &Request,
        deadline: Instant,
        is_cancelled: &dyn Fn() -> bool,
        colors: &mut Option<(Color, Option<HdrMetadata>)>,
    ) -> Result<Started, Error> {
        let Some(SessionInput {
            input: Input::Amd(input),
            color,
            hdr_metadata,
        }) = SessionInput::new(display, Encoder::Amd, request)
        else {
            return Err(Error::Amd(Failure::DeviceOrCapture));
        };
        *colors = Some((color, hdr_metadata));
        let session = create_native(input, hdr_metadata, color.is_hdr(), deadline, is_cancelled)?;
        Ok(Started {
            session: Session::Amd(session),
            encoder: Encoder::Amd,
            hdr_metadata,
        })
    }

    fn start_ffmpeg(
        display: &dyn Display,
        request: &Request,
        native: Option<(Color, Option<HdrMetadata>)>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Started, Error> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (session, hdr_metadata) =
            create_ffmpeg(display, request, native, deadline, is_cancelled)?;
        Ok(Started {
            session: Session::Avcodec(session),
            encoder: Encoder::AmdFfmpeg,
            hdr_metadata,
        })
    }
}

/// Whether nothing the client negotiated or the settings ask for is lost
fn can_ffmpeg_replace_native(request: &Request) -> bool {
    let video = settings::get().video;
    let amd = &video.amd;
    let stream = &request.stream;
    let uses_native_options = amd.amd_av1_tiles != 0
        || amd.amd_ltr_frames != 0
        || amd.amd_input_queue_size != 0
        || [
            amd.amd_smart_access_video,
            amd.amd_lowlatency_mode,
            amd.amd_high_motion_quality_boost,
            amd.amd_av1_screen_content,
            amd.amd_av1_latency_mode,
        ]
        .iter()
        .any(|option| option.get().is_some());
    video.encoder.to_bytes().is_empty()
        && !uses_native_options
        && !stream.is_yuv444
        && !(stream.format == VideoFormat::H264 && stream.is_ten_bit)
        && !stream.has_intra_refresh
        && (stream.reference_frames == 0
            || Encoder::AmdFfmpeg
                .get_capabilities(stream.format)
                .has_reference_limit)
}

/// Drops the session, which enters the driver, and then the display its images come from
pub fn destroy(session: Session, display: Arc<dyn Display>, reason: &str) {
    match GATE.begin_teardown(Instant::now() + TEARDOWN_TIMEOUT) {
        Admission::Granted => {}
        Admission::Quarantined => {
            error!("AMF: abandoning the {reason} session because the AMD runtime is quarantined");
            std::mem::forget(session);
            return;
        }
        Admission::Busy => {
            // The driver works, and the GPU has few encoder sessions to leak. The capture doesn't
            // have to wait for this one.
            drop(display);
            defer_destruction(session, reason);
            return;
        }
    }
    let has_completed = run_with_timeout(move || {
        let _teardown = matches!(session, Session::Avcodec(_)).then(|| TEARDOWN.lock());
        drop(session);
        drop(display);
    });
    GATE.end_teardown(has_completed);
    if !has_completed {
        error!(
            "AMF: {reason} teardown exceeded 5 seconds; quarantining AMD encoding until host restart"
        );
    }
}

fn defer_destruction(session: Session, reason: &str) {
    warn!(
        "AMF: {reason} teardown could not acquire the AMD runtime fence before its deadline; deferring destruction instead of abandoning a healthy session"
    );
    let label = reason.to_owned();
    let supervisor = thread::Builder::new().spawn(move || {
        if !matches!(
            GATE.begin_teardown(Instant::now() + Duration::from_secs(30)),
            Admission::Granted
        ) {
            error!(
                "AMF: deferred {label} teardown never acquired the runtime fence; abandoning the session"
            );
            std::mem::forget(session);
            return;
        }
        let has_completed = run_with_timeout(move || {
            let _teardown = TEARDOWN.lock();
            drop(session);
        });
        GATE.end_teardown(has_completed);
        if has_completed {
            info!("AMF: deferred {label} teardown completed");
        } else {
            error!(
                "AMF: deferred {label} teardown exceeded 5 seconds; quarantining AMD encoding until host restart"
            );
        }
    });
    if let Err(e) = supervisor {
        error!("AMF: could not start the deferred {reason} teardown supervisor: {e}");
    }
}

/// Presents another version of the driver to FFmpeg until it's dropped
pub struct Main10Override {
    _device: Buffer,
    context: *mut AmfDeviceContext,
    version: i64,
}

impl Drop for Main10Override {
    fn drop(&mut self) {
        unsafe { (*self.context).version = self.version };
    }
}

/// The start of AVAMFDeviceContext, whose header is C++
#[repr(C)]
struct AmfDeviceContext {
    library: *mut c_void,
    factory: *mut c_void,
    trace_writer: *mut c_void,
    version: i64,
}

/// FFmpeg refuses HEVC Main10 below AMF 1.4.32, but the Radeon Pro 5500 XT encodes it with its
/// last driver, 1.4.31. The device is the D3D11 one of the frames.
pub fn override_main10_check(
    context: &mut sys::AVCodecContext,
    device: &Buffer,
) -> Option<Main10Override> {
    const REQUIRED: i64 = 1 << 48 | 4 << 32 | 32 << 16;
    let to_text = |version: i64| amf::describe_version(version as u64);

    let adapter = unsafe {
        let device = &*(*device.as_ptr()).data.cast::<sys::AVHWDeviceContext>();
        // The first field of AVD3D11VADeviceContext
        let device = *device.hwctx.cast::<*mut c_void>();
        let device = ID3D11Device::from_raw_borrowed(&device)?;
        let adapter = device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?;
        adapter.GetDesc().ok()?
    };
    let ids = format!("{:x}:{:x}", adapter.VendorId, adapter.DeviceId);
    match amf::get_runtime_version() {
        Some(version) => info!(
            "AMF Main10 override: AMF runtime version {} on adapter {ids}.",
            to_text(version as i64)
        ),
        None => info!("AMF Main10 override: AMF runtime version unknown."),
    }
    if (adapter.VendorId, adapter.DeviceId) != (0x1002, 0x7340) {
        info!(
            "AMF Main10 override: adapter {ids} is not the validated Radeon Pro 5500 XT (1002:7340); leaving FFmpeg's AMF Main10 gate untouched."
        );
        return None;
    }

    let mut derived = std::ptr::null_mut();
    let result = unsafe {
        sys::av_hwdevice_ctx_create_derived(
            &mut derived,
            sys::AV_HWDEVICE_TYPE_AMF,
            device.as_ptr(),
            0,
        )
    };
    if result != 0 {
        warn!(
            "AMF Main10 override: failed to derive AMF device context for Radeon Pro 5500 XT Main10 compatibility: {}",
            describe_error(result)
        );
        return None;
    }
    let device = unsafe { Buffer::from_raw(derived) }?;
    let amf_context = unsafe {
        (*(*device.as_ptr()).data.cast::<sys::AVHWDeviceContext>())
            .hwctx
            .cast::<AmfDeviceContext>()
    };
    let version = unsafe { (*amf_context).version };
    if version >> 16 != (REQUIRED >> 16) - 1 {
        info!(
            "AMF Main10 override: AMF runtime {} is outside the targeted 1.4.31.x range (FFmpeg requires {} for P010); leaving FFmpeg's AMF Main10 gate untouched.",
            to_text(version),
            to_text(REQUIRED)
        );
        return None;
    }
    // The codec context frees it
    context.hw_device_ctx = unsafe { Buffer::reference(device.as_ptr()) }?.into_raw();
    unsafe { (*amf_context).version = REQUIRED };
    info!(
        "AMF Main10 override: reporting AMF {} to FFmpeg during codec validation (real runtime {}) so HEVC Main10/HDR is not refused.",
        to_text(REQUIRED),
        to_text(version)
    );
    Some(Main10Override {
        _device: device,
        context: amf_context,
        version,
    })
}
