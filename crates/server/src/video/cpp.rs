//! The capture and encode backends still in C++

use std::ffi::{c_int, c_void};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use parking_lot::Mutex;

#[cfg(windows)]
use super::backend::AmfInput;
#[cfg(any(windows, target_os = "linux"))]
use super::backend::NvencInput;
use super::backend::{
    AdapterId, AvcodecConverter, AvcodecInput, CaptureEnd, Color, Converted, Converter, Display,
    EncodeParams, Frame, FrameSink, Geometry, HdrMetadata, Image, InputGeometry, Memory, Pixels,
    PyrowaveEncoder, PyrowaveFrame, PyrowaveParams, Rational, StreamConfig, VideoFormat,
};
use super::ffmpeg::{self, sys};
use crate::WriteBytes;
#[cfg(windows)]
use crate::amf;
use crate::http::RawStr;
#[cfg(any(windows, target_os = "linux"))]
use crate::nvenc;
#[cfg(windows)]
use crate::win_capture;

#[repr(C)]
pub struct RawConfig {
    width: c_int,
    height: c_int,
    framerate: c_int,
    framerate_x100: c_int,
    bitrate_kbps: c_int,
    slices_per_frame: c_int,
    reference_frames: c_int,
    video_format: c_int,
    is_ten_bit: bool,
    is_yuv444: bool,
    forces_sdr: bool,
    prefers_ten_bit_sdr: bool,
    has_rtx_hdr: bool,
    has_intra_refresh: bool,
    is_vrr_low_latency: bool,
    is_efficient: bool,
    needs_stable_images: bool,
    desk_client: RawStr,
}

impl From<&StreamConfig> for RawConfig {
    fn from(config: &StreamConfig) -> Self {
        Self {
            width: config.width,
            height: config.height,
            framerate: config.framerate,
            framerate_x100: config.framerate_x100,
            bitrate_kbps: config.bitrate_kbps,
            slices_per_frame: config.slices_per_frame,
            reference_frames: config.reference_frames,
            video_format: config.format as c_int,
            is_ten_bit: config.is_ten_bit,
            is_yuv444: config.is_yuv444,
            forces_sdr: config.forces_sdr,
            prefers_ten_bit_sdr: config.prefers_ten_bit_sdr,
            has_rtx_hdr: config.has_rtx_hdr,
            has_intra_refresh: config.has_intra_refresh,
            is_vrr_low_latency: config.is_vrr_low_latency,
            is_efficient: config.is_efficient,
            needs_stable_images: config.needs_stable_images,
            desk_client: config.desk_client.as_str().into(),
        }
    }
}

impl RawConfig {
    /// # Safety
    /// The strings are valid.
    pub unsafe fn to_config(&self) -> Option<StreamConfig> {
        Some(StreamConfig {
            width: self.width,
            height: self.height,
            framerate: self.framerate,
            framerate_x100: self.framerate_x100,
            bitrate_kbps: self.bitrate_kbps,
            slices_per_frame: self.slices_per_frame,
            reference_frames: self.reference_frames,
            format: match self.video_format {
                0 => VideoFormat::H264,
                1 => VideoFormat::Hevc,
                2 => VideoFormat::Av1,
                3 => VideoFormat::Pyrowave,
                _ => return None,
            },
            is_ten_bit: self.is_ten_bit,
            is_yuv444: self.is_yuv444,
            forces_sdr: self.forces_sdr,
            prefers_ten_bit_sdr: self.prefers_ten_bit_sdr,
            has_rtx_hdr: self.has_rtx_hdr,
            has_intra_refresh: self.has_intra_refresh,
            is_vrr_low_latency: self.is_vrr_low_latency,
            is_efficient: self.is_efficient,
            needs_stable_images: self.needs_stable_images,
            desk_client: String::from_utf8_lossy(unsafe { self.desk_client.as_bytes() })
                .into_owned(),
        })
    }
}

/// How long ago, -1 for unknown
#[repr(C)]
struct RawTimestamps {
    captured_ns: i64,
    processed_ns: i64,
}

impl RawTimestamps {
    fn get(&self) -> (Option<Instant>, Option<Instant>) {
        let now = Instant::now();
        let to_instant = |ns: i64| {
            let age = Duration::from_nanos(ns.try_into().ok()?);
            now.checked_sub(age)
        };
        (to_instant(self.captured_ns), to_instant(self.processed_ns))
    }
}

#[repr(C)]
struct RawEncodeParams {
    config: RawConfig,
    pixels: c_int,
    color: Color,
    hdr_metadata: *const HdrMetadata,
}

impl RawEncodeParams {
    fn new(params: &EncodeParams) -> Self {
        Self {
            config: params.config.into(),
            pixels: params.pixels as c_int,
            color: params.color,
            hdr_metadata: params
                .hdr_metadata
                .as_ref()
                .map_or(ptr::null(), ptr::from_ref),
        }
    }
}

#[repr(C)]
struct RawSink {
    context: *mut c_void,
    has_cursor: unsafe extern "C" fn(context: *mut c_void) -> bool,
    pull: unsafe extern "C" fn(context: *mut c_void) -> *mut RawImage,
    push: unsafe extern "C" fn(
        context: *mut c_void,
        address: *const c_void,
        timestamps: *const RawTimestamps,
        is_placeholder: bool,
    ) -> bool,
    report_idle: unsafe extern "C" fn(context: *mut c_void) -> bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageInfo {
    address: *const c_void,
    is_shared_with_devices: bool,
}

enum RawDisplay {}
enum RawImage {}
enum RawConverter {}
enum RawPyrowave {}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Backends {
    get_display_names: unsafe extern "C" fn(c_int, *mut c_void, WriteBytes),
    open_display: unsafe extern "C" fn(
        c_int,
        RawStr,
        *const RawConfig,
        *const AdapterId,
        bool,
    ) -> *mut RawDisplay,
    open_synthetic_display:
        unsafe extern "C" fn(c_int, *const RawConfig, *const AdapterId, bool) -> *mut RawDisplay,
    free_display: unsafe extern "C" fn(*mut RawDisplay),
    get_geometry: unsafe extern "C" fn(*const RawDisplay, *mut Geometry),
    get_input_geometry: unsafe extern "C" fn(*const RawDisplay, *mut InputGeometry) -> bool,
    get_input_output: unsafe extern "C" fn(*const RawDisplay, *mut c_void, WriteBytes),
    get_refresh_rate: unsafe extern "C" fn(*const RawDisplay, *mut c_int, *mut c_int) -> bool,
    get_adapter: unsafe extern "C" fn(*const RawDisplay, *mut AdapterId) -> bool,
    is_hdr: unsafe extern "C" fn(*mut RawDisplay) -> bool,
    get_hdr_metadata: unsafe extern "C" fn(*mut RawDisplay, *mut HdrMetadata) -> bool,
    capture: unsafe extern "C" fn(*mut RawDisplay, *const RawSink) -> c_int,
    is_event_driven: unsafe extern "C" fn(*const RawDisplay) -> bool,
    request_refresh: unsafe extern "C" fn(*mut RawDisplay),
    request_stop: unsafe extern "C" fn(*mut RawDisplay),
    prepare_for_reinit: unsafe extern "C" fn(*mut RawDisplay),
    commit_pending_metadata: unsafe extern "C" fn(*mut RawDisplay) -> bool,
    is_codec_supported: unsafe extern "C" fn(*mut RawDisplay, RawStr, *const RawConfig) -> bool,

    create_image: unsafe extern "C" fn(*mut RawDisplay, *mut ImageInfo) -> *mut RawImage,
    free_image: unsafe extern "C" fn(*mut RawImage),
    fill_placeholder: unsafe extern "C" fn(*mut RawDisplay, *mut RawImage) -> bool,
    get_pixels: unsafe extern "C" fn(*const RawImage, *mut usize, *mut usize) -> *const u8,
    is_retained: unsafe extern "C" fn(*const RawImage) -> bool,

    create_avcodec: unsafe extern "C" fn(
        *mut RawDisplay,
        *const RawEncodeParams,
        *mut bool,
    ) -> *mut RawConverter,
    create_nvenc:
        unsafe extern "C" fn(*mut RawDisplay, *const RawEncodeParams) -> *mut RawConverter,
    create_amf: unsafe extern "C" fn(*mut RawDisplay, *const RawEncodeParams) -> *mut RawConverter,
    free_converter: unsafe extern "C" fn(*mut RawConverter),
    initialize: unsafe extern "C" fn(*mut RawConverter) -> c_int,
    convert: unsafe extern "C" fn(
        *mut RawConverter,
        *mut RawImage,
        *mut RawTimestamps,
        *mut bool,
    ) -> bool,
    get_encoder: unsafe extern "C" fn(*mut RawConverter) -> *mut c_void,
    close: unsafe extern "C" fn(*mut RawConverter) -> bool,
    is_converter_codec_supported:
        unsafe extern "C" fn(*mut RawConverter, RawStr, *const RawConfig) -> bool,
    create_device_context: unsafe extern "C" fn(*mut RawConverter, c_int) -> *mut sys::AVBufferRef,
    init_frames_context: unsafe extern "C" fn(*mut RawConverter, *mut sys::AVHWFramesContext),
    init_codec_options: unsafe extern "C" fn(
        *mut RawConverter,
        *mut sys::AVCodecContext,
        *mut *mut sys::AVDictionary,
    ),
    set_frame:
        unsafe extern "C" fn(*mut RawConverter, *mut sys::AVFrame, *mut sys::AVBufferRef) -> bool,
    get_frame: unsafe extern "C" fn(*mut RawConverter) -> *mut sys::AVFrame,

    create_pyrowave:
        unsafe extern "C" fn(*mut RawDisplay, *const PyrowaveParams) -> *mut RawPyrowave,
    free_pyrowave: unsafe extern "C" fn(*mut RawPyrowave),
    encode_pyrowave: unsafe extern "C" fn(
        *mut RawPyrowave,
        *mut RawImage,
        *mut c_void,
        WriteBytes,
        *mut usize,
    ) -> c_int,
    set_pyrowave_bitrate: unsafe extern "C" fn(*mut RawPyrowave, c_int),
    start_pyrowave_frame: unsafe extern "C" fn(*mut RawPyrowave, i64),

    /// Writes why not
    probe_pyrowave: unsafe extern "C" fn(*const AdapterId, *mut c_void, WriteBytes) -> bool,

    map_output_name: unsafe extern "C" fn(RawStr, *mut c_void, WriteBytes),
    is_output_active: unsafe extern "C" fn(RawStr) -> bool,
    set_thread_priority: unsafe extern "C" fn(is_critical: bool),
    enable_mouse_keys: unsafe extern "C" fn(),
    #[cfg(target_os = "linux")]
    get_rtx_hdr_peak: unsafe extern "C" fn(generation: *mut u32) -> c_int,
    #[cfg(target_os = "linux")]
    has_cuda: bool,
    #[cfg(target_os = "linux")]
    has_vulkan: bool,
    #[cfg(windows)]
    has_active_physical_display: unsafe extern "C" fn() -> bool,
    #[cfg(windows)]
    get_wgc_adapter: unsafe extern "C" fn(*mut AdapterId, *mut c_void, WriteBytes) -> bool,
    #[cfg(windows)]
    resolve_output_adapter: unsafe extern "C" fn(RawStr, *mut AdapterId) -> bool,
    #[cfg(windows)]
    resolve_automatic_output:
        unsafe extern "C" fn(*const AdapterId, *mut AdapterId, *mut c_void, WriteBytes) -> bool,
    #[cfg(windows)]
    resolve_adapter: unsafe extern "C" fn(bool, *mut c_void, WriteResolution),
}

/// The adapter is null if there is none
#[cfg(windows)]
type WriteResolution = unsafe extern "C" fn(
    context: *mut c_void,
    adapter: *const AdapterId,
    status: RawStr,
    description: RawStr,
    pnp_id: RawStr,
);

static BACKENDS: OnceLock<Backends> = OnceLock::new();

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_set_backends(backends: *const Backends) {
    let _ = BACKENDS.set(unsafe { *backends });
}

fn backends() -> &'static Backends {
    BACKENDS.get().expect("registered at startup")
}

struct CppImage {
    handle: *mut RawImage,
    info: ImageInfo,
}

unsafe impl Send for CppImage {}
unsafe impl Sync for CppImage {}

impl CppImage {
    fn get(image: &dyn Image) -> &Self {
        let image: &dyn std::any::Any = image;
        image.downcast_ref().expect("an image of a C++ display")
    }

    fn is_retained(image: &Arc<dyn Image>) -> bool {
        unsafe { (backends().is_retained)(Self::get(&**image).handle) }
    }
}

impl Image for CppImage {
    fn get_pixels(&self) -> Option<Pixels<'_>> {
        if self.info.is_shared_with_devices {
            return None;
        }
        let (mut length, mut row_pitch) = (0, 0);
        let data = unsafe { (backends().get_pixels)(self.handle, &mut length, &mut row_pitch) };
        (!data.is_null()).then(|| Pixels {
            data: unsafe { slice::from_raw_parts(data, length) },
            row_pitch,
        })
    }

    fn is_shared_with_devices(&self) -> bool {
        self.info.is_shared_with_devices
    }
}

impl Drop for CppImage {
    fn drop(&mut self) {
        unsafe { (backends().free_image)(self.handle) };
    }
}

struct Sink<'a> {
    sink: &'a mut dyn FrameSink,
    lent: &'a Mutex<Vec<Arc<dyn Image>>>,
}

unsafe extern "C" fn has_cursor(context: *mut c_void) -> bool {
    unsafe { &*context.cast::<Sink>() }.sink.has_cursor()
}

unsafe extern "C" fn pull(context: *mut c_void) -> *mut RawImage {
    let Sink { sink, lent } = unsafe { &mut *context.cast::<Sink>() };
    lent.lock().retain(CppImage::is_retained);
    let Some(image) = sink.pull() else {
        return ptr::null_mut();
    };
    let image = image.share();
    let handle = CppImage::get(&*image).handle;
    lent.lock().push(image);
    handle
}

unsafe extern "C" fn push(
    context: *mut c_void,
    address: *const c_void,
    timestamps: *const RawTimestamps,
    is_placeholder: bool,
) -> bool {
    let Sink { sink, lent } = unsafe { &mut *context.cast::<Sink>() };
    let image = lent
        .lock()
        .iter()
        .find(|image| CppImage::get(&***image).info.address == address)
        .cloned()
        .expect("an image from pull");
    let (captured_at, processed_at) = unsafe { &*timestamps }.get();
    let frame = Frame {
        image,
        captured_at,
        processed_at,
        is_placeholder,
    };
    sink.push(frame).is_continue()
}

unsafe extern "C" fn report_idle(context: *mut c_void) -> bool {
    unsafe { &mut *context.cast::<Sink>() }
        .sink
        .report_idle()
        .is_continue()
}

struct CppDisplay {
    /// Those C++ may still hold
    lent: Mutex<Vec<Arc<dyn Image>>>,
    input_output: String,
    handle: *mut RawDisplay,
}

unsafe impl Send for CppDisplay {}
unsafe impl Sync for CppDisplay {}

impl CppDisplay {
    fn wrap(handle: *mut RawDisplay) -> Option<Arc<dyn Display>> {
        if handle.is_null() {
            return None;
        }
        let mut output = Vec::new();
        unsafe {
            (backends().get_input_output)(handle, (&raw mut output).cast(), extend_bytes);
        }
        Some(Arc::new(Self {
            lent: Mutex::default(),
            input_output: String::from_utf8_lossy(&output).into_owned(),
            handle,
        }))
    }
}

unsafe extern "C" fn extend_bytes(context: *mut c_void, data: *const u8, length: usize) {
    if length != 0 {
        unsafe { &mut *context.cast::<Vec<u8>>() }
            .extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
    }
}

impl Display for CppDisplay {
    fn get_geometry(&self) -> Geometry {
        let mut geometry = Geometry::default();
        unsafe { (backends().get_geometry)(self.handle, &mut geometry) };
        geometry
    }

    fn get_input_geometry(&self) -> Option<InputGeometry> {
        let mut geometry = InputGeometry::default();
        unsafe { (backends().get_input_geometry)(self.handle, &mut geometry) }.then_some(geometry)
    }

    fn get_input_output(&self) -> &str {
        &self.input_output
    }

    fn get_refresh_rate(&self) -> Option<Rational> {
        let (mut numerator, mut denominator) = (0, 0);
        unsafe { (backends().get_refresh_rate)(self.handle, &mut numerator, &mut denominator) }
            .then_some(Rational {
                numerator,
                denominator,
            })
    }

    fn get_adapter(&self) -> Option<AdapterId> {
        let mut adapter = AdapterId::default();
        unsafe { (backends().get_adapter)(self.handle, &mut adapter) }.then_some(adapter)
    }

    fn is_hdr(&self) -> bool {
        unsafe { (backends().is_hdr)(self.handle) }
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        let mut metadata = HdrMetadata::default();
        unsafe { (backends().get_hdr_metadata)(self.handle, &mut metadata) }.then_some(metadata)
    }

    fn create_image(&self) -> Option<Box<dyn Image>> {
        let mut info = ImageInfo {
            address: ptr::null(),
            is_shared_with_devices: false,
        };
        let handle = unsafe { (backends().create_image)(self.handle, &mut info) };
        (!handle.is_null()).then(|| Box::new(CppImage { handle, info }) as _)
    }

    fn fill_placeholder(&self, image: &mut dyn Image) -> bool {
        unsafe { (backends().fill_placeholder)(self.handle, CppImage::get(image).handle) }
    }

    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd {
        const REINIT: c_int = 1;
        const ERROR: c_int = 4;
        let mut context = Sink {
            sink,
            lent: &self.lent,
        };
        let sink = RawSink {
            context: (&raw mut context).cast(),
            has_cursor,
            pull,
            push,
            report_idle,
        };
        let end = unsafe { (backends().capture)(self.handle, &sink) };
        self.lent.lock().retain(CppImage::is_retained);
        match end {
            REINIT => CaptureEnd::Reinit,
            ERROR => CaptureEnd::Failed,
            _ => CaptureEnd::Stopped,
        }
    }

    fn is_event_driven(&self) -> bool {
        unsafe { (backends().is_event_driven)(self.handle) }
    }

    fn request_refresh(&self) {
        unsafe { (backends().request_refresh)(self.handle) };
    }

    fn request_stop(&self) {
        unsafe { (backends().request_stop)(self.handle) };
    }

    fn prepare_for_reinit(&self) {
        unsafe { (backends().prepare_for_reinit)(self.handle) };
    }

    fn commit_pending_metadata(&self) -> bool {
        unsafe { (backends().commit_pending_metadata)(self.handle) }
    }

    fn is_codec_supported(&self, codec: &str, config: &StreamConfig) -> bool {
        unsafe { (backends().is_codec_supported)(self.handle, codec.into(), &config.into()) }
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput> {
        let mut is_in_memory = false;
        let converter = CppConverter::wrap(unsafe {
            (backends().create_avcodec)(
                self.handle,
                &RawEncodeParams::new(params),
                &mut is_in_memory,
            )
        });
        if is_in_memory {
            return Some(AvcodecInput::Memory);
        }
        Some(AvcodecInput::Gpu(Box::new(converter?)))
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn create_nvenc_input(&self, params: &EncodeParams) -> Option<Box<dyn NvencInput>> {
        let converter = CppConverter::wrap(unsafe {
            (backends().create_nvenc)(self.handle, &RawEncodeParams::new(params))
        });
        Some(Box::new(converter?))
    }

    #[cfg(windows)]
    fn create_amf_input(&self, params: &EncodeParams) -> Option<Box<dyn AmfInput>> {
        let converter = CppConverter::wrap(unsafe {
            (backends().create_amf)(self.handle, &RawEncodeParams::new(params))
        });
        Some(Box::new(converter?))
    }

    fn create_pyrowave_encoder(&self, params: &PyrowaveParams) -> Option<Box<dyn PyrowaveEncoder>> {
        let handle = unsafe { (backends().create_pyrowave)(self.handle, params) };
        (!handle.is_null()).then(|| {
            Box::new(CppPyrowave {
                handle,
                images: Vec::new(),
            }) as _
        })
    }
}

impl Drop for CppDisplay {
    fn drop(&mut self) {
        unsafe { (backends().free_display)(self.handle) };
    }
}

struct CppConverter(*mut RawConverter);

unsafe impl Send for CppConverter {}

impl CppConverter {
    fn wrap(handle: *mut RawConverter) -> Option<Self> {
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for CppConverter {
    fn drop(&mut self) {
        unsafe { (backends().free_converter)(self.0) };
    }
}

impl Converter for CppConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let mut timestamps = RawTimestamps {
            captured_ns: -1,
            processed_ns: -1,
        };
        let mut is_repeat = false;
        let image = CppImage::get(image).handle;
        if !unsafe { (backends().convert)(self.0, image, &mut timestamps, &mut is_repeat) } {
            return None;
        }
        let (captured_at, processed_at) = timestamps.get();
        Some(Converted {
            is_repeat,
            captured_at,
            processed_at,
        })
    }
}

impl AvcodecConverter for CppConverter {
    fn initialize(&mut self) -> bool {
        unsafe { (backends().initialize)(self.0) == 0 }
    }

    fn is_codec_supported(&self, codec: &str, config: &StreamConfig) -> bool {
        unsafe { (backends().is_converter_codec_supported)(self.0, codec.into(), &config.into()) }
    }

    fn create_device_context(
        &mut self,
        derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        let derived = derived.unwrap_or(sys::AV_HWDEVICE_TYPE_NONE) as c_int;
        unsafe { ffmpeg::Buffer::from_raw((backends().create_device_context)(self.0, derived)) }
    }

    fn init_frames_context(&mut self, frames: &mut sys::AVHWFramesContext) {
        unsafe { (backends().init_frames_context)(self.0, frames) };
    }

    fn init_codec_options(
        &mut self,
        context: &mut sys::AVCodecContext,
        options: &mut *mut sys::AVDictionary,
    ) {
        unsafe { (backends().init_codec_options)(self.0, context, options) };
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let frames = frames.map_or(ptr::null_mut(), ffmpeg::Buffer::as_ptr);
        unsafe { (backends().set_frame)(self.0, frame.into_raw(), frames) }
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        unsafe { &mut *(backends().get_frame)(self.0) }
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl NvencInput for CppConverter {
    fn initialize(&mut self) -> bool {
        unsafe { (backends().initialize)(self.0) == 0 }
    }

    fn get_encoder(&mut self) -> &mut nvenc::Encoder {
        unsafe { &mut *(backends().get_encoder)(self.0).cast() }
    }

    fn close(&mut self) -> bool {
        unsafe { (backends().close)(self.0) }
    }
}

#[cfg(windows)]
impl AmfInput for CppConverter {
    fn initialize(&mut self) -> Result<(), amf::Failure> {
        match unsafe { (backends().initialize)(self.0) } {
            0 => Ok(()),
            1 => Err(amf::Failure::EncoderCreate),
            2 => Err(amf::Failure::EncoderInit),
            3 => Err(amf::Failure::UnsupportedFormat),
            5 => Err(amf::Failure::Conversion),
            _ => Err(amf::Failure::DeviceOrCapture),
        }
    }

    fn get_encoder(&mut self) -> &mut amf::Encoder {
        unsafe { &mut *(backends().get_encoder)(self.0).cast() }
    }
}

struct CppPyrowave {
    handle: *mut RawPyrowave,
    /// Those C++ may still hold
    images: Vec<Arc<dyn Image>>,
}

unsafe impl Send for CppPyrowave {}

impl PyrowaveEncoder for CppPyrowave {
    fn encode(&mut self, image: &Arc<dyn Image>, output: &mut Vec<u8>) -> PyrowaveFrame {
        output.clear();
        let mut critical_bytes = 0;
        let result = unsafe {
            (backends().encode_pyrowave)(
                self.handle,
                CppImage::get(&**image).handle,
                ptr::from_mut(output).cast(),
                extend_bytes,
                &mut critical_bytes,
            )
        };
        self.images.retain(CppImage::is_retained);
        if CppImage::is_retained(image) {
            self.images.push(image.clone());
        }
        match result {
            0 => PyrowaveFrame::Encoded { critical_bytes },
            1.. => PyrowaveFrame::Skipped,
            _ => PyrowaveFrame::Failed,
        }
    }

    fn set_bitrate(&mut self, bitrate_kbps: i32) {
        unsafe { (backends().set_pyrowave_bitrate)(self.handle, bitrate_kbps) };
    }

    fn start_frame(&mut self, at: Instant) {
        unsafe { (backends().start_pyrowave_frame)(self.handle, at.elapsed().as_nanos() as i64) };
    }
}

impl Drop for CppPyrowave {
    fn drop(&mut self) {
        unsafe { (backends().free_pyrowave)(self.handle) };
    }
}

#[cfg(windows)]
pub fn get_display_names(_: Memory) -> Vec<String> {
    win_capture::get_display_names()
}

#[cfg(windows)]
pub use win_capture::open_display;

/// A display without a screen: black frames for a stream of input alone, or to probe an encoder with
#[cfg(windows)]
pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    _is_black: bool,
) -> Option<Arc<dyn Display>> {
    win_capture::open_synthetic_display(memory, config, adapter)
}

#[cfg(not(windows))]
pub fn get_display_names(memory: Memory) -> Vec<String> {
    unsafe extern "C" fn add(context: *mut c_void, data: *const u8, length: usize) {
        let mut name = Vec::new();
        unsafe {
            extend_bytes((&raw mut name).cast(), data, length);
            (*context.cast::<Vec<String>>()).push(String::from_utf8_lossy(&name).into_owned());
        }
    }
    let mut names = Vec::new();
    unsafe { (backends().get_display_names)(memory as c_int, (&raw mut names).cast(), add) };
    names
}

/// `pads_output` shows the display 1:1 at the top left instead of scaling it to the stream
#[cfg(not(windows))]
pub fn open_display(
    memory: Memory,
    name: &str,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    pads_output: bool,
) -> Option<Arc<dyn Display>> {
    let adapter = adapter.as_ref().map_or(ptr::null(), ptr::from_ref);
    CppDisplay::wrap(unsafe {
        (backends().open_display)(
            memory as c_int,
            name.into(),
            &config.into(),
            adapter,
            pads_output,
        )
    })
}

/// A display without a screen: black frames for a stream of input alone, else to probe an encoder
/// with. None where there is none.
#[cfg(not(windows))]
pub fn open_synthetic_display(
    memory: Memory,
    config: &StreamConfig,
    adapter: Option<AdapterId>,
    is_black: bool,
) -> Option<Arc<dyn Display>> {
    let adapter = adapter.as_ref().map_or(ptr::null(), ptr::from_ref);
    CppDisplay::wrap(unsafe {
        (backends().open_synthetic_display)(memory as c_int, &config.into(), adapter, is_black)
    })
}

/// The capture's name of an output configured by its device ID
pub fn map_output_name(name: &str) -> String {
    let mut mapped = Vec::new();
    unsafe { (backends().map_output_name)(name.into(), (&raw mut mapped).cast(), extend_bytes) };
    String::from_utf8_lossy(&mapped).into_owned()
}

pub fn is_output_active(name: &str) -> bool {
    unsafe { (backends().is_output_active)(name.into()) }
}

/// The GPU the last WGC capture ran on and its output
#[cfg(windows)]
pub fn get_wgc_adapter() -> Option<(AdapterId, String)> {
    let (mut adapter, mut output) = (AdapterId::default(), Vec::new());
    unsafe { (backends().get_wgc_adapter)(&mut adapter, (&raw mut output).cast(), extend_bytes) }
        .then(|| (adapter, String::from_utf8_lossy(&output).into_owned()))
}

#[cfg(windows)]
pub fn resolve_output_adapter(output: &str) -> Option<AdapterId> {
    let mut adapter = AdapterId::default();
    unsafe { (backends().resolve_output_adapter)(output.into(), &mut adapter) }.then_some(adapter)
}

/// The output a stream would capture and its GPU, of the required one if there is any
#[cfg(windows)]
pub fn resolve_automatic_output(required: Option<AdapterId>) -> Option<(String, AdapterId)> {
    let (mut adapter, mut output) = (AdapterId::default(), Vec::new());
    unsafe {
        (backends().resolve_automatic_output)(
            required.as_ref().map_or(ptr::null(), ptr::from_ref),
            &mut adapter,
            (&raw mut output).cast(),
            extend_bytes,
        )
    }
    .then(|| (String::from_utf8_lossy(&output).into_owned(), adapter))
}

#[cfg(windows)]
#[derive(Default)]
pub struct AdapterResolution {
    pub adapter: Option<AdapterId>,
    pub status: String,
    pub description: String,
    pub pnp_id: String,
}

/// The GPU set in the settings. `prefers_any` takes the one with the most memory if none is.
#[cfg(windows)]
pub fn resolve_adapter(prefers_any: bool) -> AdapterResolution {
    unsafe extern "C" fn write(
        context: *mut c_void,
        adapter: *const AdapterId,
        status: RawStr,
        description: RawStr,
        pnp_id: RawStr,
    ) {
        let to_string =
            |text: RawStr| String::from_utf8_lossy(unsafe { text.as_bytes() }).into_owned();
        *unsafe { &mut *context.cast::<AdapterResolution>() } = AdapterResolution {
            adapter: unsafe { adapter.as_ref() }.copied(),
            status: to_string(status),
            description: to_string(description),
            pnp_id: to_string(pnp_id),
        };
    }
    let mut resolution = AdapterResolution::default();
    unsafe { (backends().resolve_adapter)(prefers_any, (&raw mut resolution).cast(), write) };
    resolution
}

/// Err is why not, empty if it's not built
pub fn probe_pyrowave(adapter: Option<AdapterId>) -> Result<(), String> {
    let mut reason = Vec::new();
    let is_supported = unsafe {
        (backends().probe_pyrowave)(
            adapter.as_ref().map_or(ptr::null(), ptr::from_ref),
            (&raw mut reason).cast(),
            extend_bytes,
        )
    };
    if is_supported {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&reason).into_owned())
    }
}

/// Critical for a capture, else high
pub fn set_thread_priority(is_critical: bool) {
    unsafe { (backends().set_thread_priority)(is_critical) };
}

/// Makes the system draw a cursor also when no mouse is attached, as after a KVM switch
pub fn enable_mouse_keys() {
    unsafe { (backends().enable_mouse_keys)() };
}

/// The peak brightness RTX HDR converts to, in nits, and which change it's from; 0 for none
#[cfg(target_os = "linux")]
pub fn get_rtx_hdr_peak() -> (u32, i32) {
    let mut generation = 0;
    let peak = unsafe { (backends().get_rtx_hdr_peak)(&mut generation) };
    (generation, peak)
}

#[cfg(target_os = "linux")]
pub fn has_cuda() -> bool {
    backends().has_cuda
}

#[cfg(target_os = "linux")]
pub fn has_vulkan() -> bool {
    backends().has_vulkan
}

#[cfg(windows)]
pub fn has_active_physical_display() -> bool {
    unsafe { (backends().has_active_physical_display)() }
}
