//! Encoder inputs in the memory of NVIDIA GPUs

use std::ffi::{CStr, c_char, c_void};
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, OnceLock};

use log::{debug, error, info};
use parking_lot::Mutex;

use super::egl::{Context, Display};
use super::gl::{self, Loader, Scaler, Target};
use super::rtx_hdr::{self, Foreground};
use super::truehdr::TrueHdrFilter;
use super::{Content, ConverterParams, LinuxImage, get_components, prepare_frame};
use crate::nvenc::{self, CUDA_MEMORY_ARRAY, CUDA_MEMORY_DEVICE, Cuda, CudaCopy};
use crate::video::backend::{
    AvcodecConverter, Converted, Converter, EncodeParams, Image, NvencInput, PixelFormat,
    StreamConfig,
};
use crate::video::ffmpeg::linux::AVCUDADeviceContext;
use crate::video::ffmpeg::{self, sys};

/// Whether the build has the kernels. Without them NVIDIA encoders get frames from memory.
pub const IS_AVAILABLE: bool = cfg!(feature = "cuda");

#[cfg(feature = "cuda")]
static KERNELS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernels.fatbin"));
#[cfg(not(feature = "cuda"))]
static KERNELS: &[u8] = &[];

/// The driver, tried again after a failure
pub fn get_api() -> Option<&'static Cuda> {
    static API: OnceLock<Cuda> = OnceLock::new();
    static LOADING: Mutex<()> = Mutex::new(());
    if let Some(api) = API.get() {
        return Some(api);
    }
    let _loading = LOADING.lock();
    if API.get().is_none() {
        let api = Cuda::load()?;
        check(&api, unsafe { (api.init)(0) }, "Couldn't initialize cuda")?;
        let _ = API.set(api);
    }
    API.get()
}

/// None for an error, which it logs
pub fn check(api: &Cuda, result: i32, message: &str) -> Option<()> {
    if result == 0 {
        return Some(());
    }
    let describe = |get: unsafe extern "system" fn(i32, *mut *const c_char) -> i32| {
        let mut text = ptr::null();
        unsafe { get(result, &mut text) };
        if text.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    };
    let (name, text) = (describe(api.get_error_name), describe(api.get_error_text));
    error!("{message}: {name}:{text}");
    None
}

/// The context of a GPU that everything in the process shares
pub struct Primary {
    pub api: &'static Cuda,
    pub raw: *mut c_void,
    device: i32,
}

unsafe impl Send for Primary {}
unsafe impl Sync for Primary {}

impl Primary {
    pub fn retain(device: i32) -> Option<Arc<Self>> {
        // FFmpeg refuses to share a context with other flags
        const BLOCKING_SYNC: u32 = 4;
        const ALREADY_ACTIVE: i32 = 708;

        let api = get_api()?;
        let result = unsafe { (api.set_primary_context_flags)(device, BLOCKING_SYNC) };
        if result != ALREADY_ACTIVE {
            check(api, result, "Couldn't configure the CUDA context")?;
        }
        let mut raw = ptr::null_mut();
        check(
            api,
            unsafe { (api.retain_primary_context)(&mut raw, device) },
            "Couldn't retain the CUDA context",
        )?;
        Some(Arc::new(Self { api, raw, device }))
    }

    /// Of the first GPU, the only one supported
    pub fn retain_first() -> Option<Arc<Self>> {
        Self::retain(get_first_device(get_api()?)?)
    }

    /// Makes it current on this thread until the returned value is dropped
    pub fn enter(&self) -> Option<Entered<'_>> {
        let result = unsafe { (self.api.push_context)(self.raw) };
        self.check(result, "Couldn't make the CUDA context current")?;
        Some(Entered(self))
    }

    pub fn check(&self, result: i32, message: &str) -> Option<()> {
        check(self.api, result, message)
    }
}

impl Drop for Primary {
    fn drop(&mut self) {
        let result = unsafe { (self.api.release_primary_context)(self.device) };
        self.check(result, "Couldn't release the CUDA context");
    }
}

pub struct Entered<'a>(&'a Primary);

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        let mut popped = ptr::null_mut();
        let result = unsafe { (self.0.api.pop_context)(&mut popped) };
        self.0.check(result, "Couldn't restore CUDA context");
    }
}

fn get_first_device(api: &Cuda) -> Option<i32> {
    let mut device = 0;
    let result = unsafe { (api.get_device)(&mut device, 0) };
    check(api, result, "Couldn't get CUDA device")?;
    Some(device)
}

pub struct Stream {
    pub primary: Arc<Primary>,
    pub raw: *mut c_void,
    /// None for one from the driver
    pub destroy: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
}

unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Stream {
    fn new(primary: Arc<Primary>) -> Option<Self> {
        const NON_BLOCKING: u32 = 1;
        let mut raw = ptr::null_mut();
        let entered = primary.enter()?;
        let result = unsafe { (primary.api.create_stream)(&mut raw, NON_BLOCKING) };
        primary.check(result, "Couldn't create cuda stream")?;
        drop(entered);
        Some(Self {
            primary,
            raw,
            destroy: None,
        })
    }

    /// Waits for everything it was given
    pub fn synchronize(&self) -> bool {
        let result = unsafe { (self.primary.api.synchronize_stream)(self.raw) };
        (self.primary)
            .check(result, "Couldn't finish CUDA conversion")
            .is_some()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let Some(_entered) = self.primary.enter() else {
            return;
        };
        self.synchronize();
        let result = match self.destroy {
            Some(destroy) => unsafe { destroy(self.raw) },
            None => unsafe { (self.primary.api.destroy_stream)(self.raw) },
        };
        (self.primary).check(result, "Couldn't destroy cuda stream");
    }
}

/// A GL texture or buffer CUDA can use, with its GL context current
pub struct Resource {
    primary: Arc<Primary>,
    raw: *mut c_void,
}

unsafe impl Send for Resource {}

impl Resource {
    /// To read from
    pub fn register_texture(primary: &Arc<Primary>, texture: glow::NativeTexture) -> Option<Self> {
        const READ_ONLY: u32 = 1;
        let (id, target) = (texture.0.get(), glow::TEXTURE_2D);
        let mut raw = ptr::null_mut();
        let result = unsafe { (primary.api.register_gl_image)(&mut raw, id, target, READ_ONLY) };
        primary.check(result, "Couldn't register texture")?;
        Some(Self {
            primary: primary.clone(),
            raw,
        })
    }

    /// To overwrite
    pub fn register_written_buffer(
        primary: &Arc<Primary>,
        buffer: glow::NativeBuffer,
    ) -> Option<Self> {
        const WRITE_DISCARD: u32 = 2;
        let mut raw = ptr::null_mut();
        let result =
            unsafe { (primary.api.register_gl_buffer)(&mut raw, buffer.0.get(), WRITE_DISCARD) };
        primary.check(result, "Couldn't register buffer")?;
        Some(Self {
            primary: primary.clone(),
            raw,
        })
    }
}

impl Drop for Resource {
    fn drop(&mut self) {
        let result = unsafe { (self.primary.api.unregister_graphics)(self.raw) };
        self.primary.check(result, "Couldn't unregister resource");
    }
}

/// GL must not use the resources while this lives
pub struct Mapping<'a> {
    stream: &'a Stream,
    resources: [*mut c_void; 2],
    is_mapped: bool,
}

impl<'a> Mapping<'a> {
    pub fn new(stream: &'a Stream, resources: [&Resource; 2]) -> Option<Self> {
        let mut resources = resources.map(|resource| resource.raw);
        let result =
            unsafe { (stream.primary.api.map_graphics)(2, resources.as_mut_ptr(), stream.raw) };
        (stream.primary).check(result, "Couldn't map GL resources in CUDA")?;
        Some(Self {
            stream,
            resources,
            is_mapped: true,
        })
    }

    pub fn get_array(&self, id: usize) -> Option<*mut c_void> {
        let mut array = ptr::null_mut();
        let api = self.stream.primary.api;
        let result = unsafe { (api.get_mapped_array)(&mut array, self.resources[id], 0, 0) };
        (self.stream.primary).check(result, "Couldn't get mapped plane array")?;
        Some(array)
    }

    pub fn get_pointer(&self, id: usize) -> Option<(u64, usize)> {
        let (mut pointer, mut size) = (0, 0);
        let api = self.stream.primary.api;
        let result =
            unsafe { (api.get_mapped_pointer)(&mut pointer, &mut size, self.resources[id]) };
        (self.stream.primary).check(result, "Couldn't get mapped buffer pointer")?;
        Some((pointer, size))
    }

    pub fn unmap(mut self) -> Option<()> {
        self.try_unmap()?;
        self.is_mapped = false;
        Some(())
    }

    fn try_unmap(&mut self) -> Option<()> {
        let api = self.stream.primary.api;
        let result =
            unsafe { (api.unmap_graphics)(2, self.resources.as_mut_ptr(), self.stream.raw) };
        (self.stream.primary).check(result, "Couldn't unmap GL resources from CUDA")
    }
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        if self.is_mapped {
            self.try_unmap();
        }
    }
}

/// Finds the render node of exactly the GPU at this address
fn find_render_node(address: &str) -> Option<PathBuf> {
    // CUDA can write it in upper case
    let directory = format!("/sys/bus/pci/devices/{}/drm", address.to_lowercase());
    let mut nodes = fs::read_dir(&directory)
        .inspect_err(|e| error!("Unable to read {directory}: {e}"))
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("renderD").is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
        });
    let node = nodes.next();
    match (node, nodes.next()) {
        (Some(node), None) => Some(PathBuf::from("/dev/dri").join(node)),
        _ => {
            error!("Unable to find the DRM render node for CUDA device {address}");
            None
        }
    }
}

fn open_render_node() -> Option<OwnedFd> {
    let api = get_api()?;
    let mut address = [0; 13];
    let result = unsafe {
        (api.get_pci_bus_id)(
            address.as_mut_ptr(),
            address.len() as i32,
            get_first_device(api)?,
        )
    };
    check(api, result, "Couldn't get CUDA device PCI bus ID")?;
    let address = unsafe { CStr::from_ptr(address.as_ptr()) }.to_string_lossy();
    debug!("Found CUDA device with PCI bus ID: {address}");
    let node = find_render_node(&address)?;
    // A primary node could become the DRM master, which the compositor needs to be
    let file = File::options()
        .read(true)
        .write(true)
        .open(&node)
        .inspect_err(|e| error!("Unable to open {}: {e}", node.display()))
        .ok()?;
    Some(file.into())
}

/// Converts with OpenGL and copies the planes to CUDA
struct GlConverter {
    params: ConverterParams,
    has_rtx_hdr: bool,
    context: Arc<Context>,
    loader: Loader,
    graphics: Option<Graphics>,
    stream: Stream,
}

struct Graphics {
    planes: [Resource; 2],
    /// Bytes in a row of either plane
    row_size: usize,
    height: usize,
    hdr: Option<(TrueHdrFilter, Foreground)>,
    scaler: Scaler,
    target: Target,
}

impl GlConverter {
    fn new(params: ConverterParams, has_rtx_hdr: bool) -> Option<Self> {
        let display = Display::open_gbm(open_render_node()?)?;
        Some(Self {
            params,
            has_rtx_hdr,
            context: Arc::new(Context::new(&display)?),
            loader: Loader::new(params.offset),
            graphics: None,
            stream: Stream::new(Primary::retain_first()?)?,
        })
    }

    fn set_target(&mut self, size: (i32, i32), format: sys::AVPixelFormat) -> Option<()> {
        let components = get_components(format)?;
        let _entered = self.stream.primary.enter()?;
        let _current = self.context.enter()?;
        let target = Target::new(&self.context, size, components.depth)?;
        let scaler = (self.params).create_scaler(&self.context, size, components.depth)?;
        let hdr = if self.has_rtx_hdr {
            let filter = TrueHdrFilter::new(&self.context, &self.stream, self.params.size)?;
            Some((filter, Foreground::new()))
        } else {
            None
        };
        let [y, uv] = target.get_textures();
        self.graphics = Some(Graphics {
            planes: [
                Resource::register_texture(&self.stream.primary, y)?,
                Resource::register_texture(&self.stream.primary, uv)?,
            ],
            row_size: (size.0 * components.step) as usize,
            height: size.1 as usize,
            hdr,
            scaler,
            target,
        });
        Some(())
    }

    /// `outputs` are the planes, with the bytes between their rows
    fn convert(&mut self, image: &dyn Image, outputs: [(u64, usize); 2]) -> Option<Converted> {
        let primary = &self.stream.primary;
        let _entered = primary.enter()?;
        let _current = self.context.enter()?;
        let graphics = self.graphics.as_mut()?;
        let scaler = &mut graphics.scaler;
        self.loader.load(&self.context, scaler, image)?;
        let image: &dyn std::any::Any = image;
        if let Some(Content::Surface(content)) = image
            .downcast_ref::<LinuxImage>()
            .map(|image| &image.content)
        {
            scaler.set_gamma(&content.gamma);
        }
        if let Some((filter, foreground)) = &mut graphics.hdr {
            let settings = rtx_hdr::get_settings();
            let is_enabled = settings.is_enabled && foreground.is_running_app();
            let (source, gamma) = scaler.get_loaded();
            let converted = filter.convert(&self.stream, source, gamma, is_enabled, &settings)?;
            scaler.set_loaded(converted);
            scaler.set_gamma(&Default::default());
        }
        scaler.convert(&graphics.target);

        let [y, uv] = &graphics.planes;
        let mapping = Mapping::new(&self.stream, [y, uv])?;
        for (id, (pointer, pitch)) in outputs.into_iter().enumerate() {
            let mut copy = CudaCopy::new();
            copy.source_type = CUDA_MEMORY_ARRAY;
            copy.source_array = mapping.get_array(id)?;
            copy.destination_type = CUDA_MEMORY_DEVICE;
            copy.destination_device = pointer;
            copy.destination_pitch = pitch;
            copy.width_in_bytes = graphics.row_size;
            copy.height = graphics.height >> id;
            let result = unsafe { (primary.api.copy_2d_async)(&copy, self.stream.raw) };
            primary.check(result, "Couldn't copy texture to CUDA frame")?;
        }
        mapping.unmap()?;
        Some(Converted::default())
    }
}

impl Drop for GlConverter {
    fn drop(&mut self) {
        let primary = self.stream.primary.clone();
        let (Some(_entered), Some(_current)) = (primary.enter(), self.context.enter()) else {
            // The contexts free what is registered in them
            if let Some(Graphics {
                planes,
                hdr,
                scaler,
                target,
                ..
            }) = self.graphics.take()
            {
                std::mem::forget((planes, scaler, target));
                if let Some((filter, _)) = hdr {
                    std::mem::forget(filter);
                }
            }
            return;
        };
        self.stream.synchronize();
        self.graphics = None;
        self.loader.clear();
    }
}

fn create_device_context() -> Option<ffmpeg::Buffer> {
    const USE_PRIMARY_CONTEXT: i32 = 1;
    let mut buffer = ptr::null_mut();
    let result = unsafe {
        sys::av_hwdevice_ctx_create(
            &mut buffer,
            sys::AV_HWDEVICE_TYPE_CUDA,
            ptr::null(),
            ptr::null_mut(),
            USE_PRIMARY_CONTEXT,
        )
    };
    if result < 0 {
        error!(
            "Failed to create a CUDA device: {}",
            ffmpeg::describe_error(result)
        );
        return None;
    }
    unsafe { ffmpeg::Buffer::from_raw(buffer) }
}

/// The frame of an FFmpeg encoder, which waits for our stream
struct CudaFrame {
    frame: ffmpeg::Frame,
    stream: *mut c_void,
}

unsafe impl Send for CudaFrame {}

impl CudaFrame {
    fn new(
        frame: ffmpeg::Frame,
        frames: Option<&ffmpeg::Buffer>,
        stream: &Stream,
    ) -> Option<(Self, sys::AVPixelFormat)> {
        let (frame, format) = prepare_frame(frame, frames)?;
        let mut frame = Self {
            frame,
            stream: stream.raw,
        };
        unsafe { (*frame.get_device()?).stream = stream.raw.cast() };
        Some((frame, format))
    }

    fn get_device(&mut self) -> Option<*mut AVCUDADeviceContext> {
        let frames = unsafe { self.frame.hw_frames_ctx.as_ref() }?;
        let frames = frames.data.cast::<sys::AVHWFramesContext>();
        Some(unsafe { (*(*frames).device_ctx).hwctx.cast() })
    }

    fn get_planes(&self) -> [(u64, usize); 2] {
        [0, 1].map(|id| (self.frame.data[id] as u64, self.frame.linesize[id] as usize))
    }
}

impl Drop for CudaFrame {
    fn drop(&mut self) {
        let stream = self.stream;
        if let Some(device) = self.get_device() {
            let current = unsafe { &mut (*device).stream };
            if ptr::eq(current.cast_const().cast(), stream) {
                *current = ptr::null_mut();
            }
        }
    }
}

/// For surfaces and an FFmpeg encoder
pub struct SurfaceConverter {
    params: ConverterParams,
    has_rtx_hdr: bool,
    /// Lets go of the stream before that's gone
    frame: Option<CudaFrame>,
    converter: Option<GlConverter>,
}

impl SurfaceConverter {
    pub fn new(params: ConverterParams, config: &StreamConfig) -> Self {
        Self {
            params,
            has_rtx_hdr: config.has_rtx_hdr,
            frame: None,
            converter: None,
        }
    }
}

impl Drop for SurfaceConverter {
    fn drop(&mut self) {
        // The frame can still be written
        if let Some(GlConverter { stream, .. }) = &self.converter
            && let Some(_entered) = stream.primary.enter()
        {
            stream.synchronize();
        }
    }
}

impl Converter for SurfaceConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let outputs = self.frame.as_ref()?.get_planes();
        self.converter.as_mut()?.convert(image, outputs)
    }
}

impl AvcodecConverter for SurfaceConverter {
    fn initialize(&mut self) -> bool {
        self.converter = GlConverter::new(self.params, self.has_rtx_hdr);
        self.converter.is_some()
    }

    fn create_device_context(
        &mut self,
        _derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        create_device_context()
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let Some(converter) = &mut self.converter else {
            return false;
        };
        let Some((frame, format)) = CudaFrame::new(frame, frames, &converter.stream) else {
            return false;
        };
        let size = (frame.frame.width, frame.frame.height);
        self.frame = Some(frame);
        converter.set_target(size, format).is_some()
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        &mut self.frame.as_mut().expect("set before").frame
    }
}

/// For surfaces and the native encoder
pub struct NvencConverter {
    params: ConverterParams,
    /// Copies of what the encoder is started with
    config: StreamConfig,
    pixels: PixelFormat,
    hdr_metadata: Option<crate::video::backend::HdrMetadata>,
    /// Has the stream
    encoder: Option<nvenc::Encoder>,
    converter: Option<GlConverter>,
}

unsafe impl Send for NvencConverter {}

impl NvencConverter {
    /// None for other formats than the encoder takes
    pub fn new(converter: ConverterParams, params: &EncodeParams) -> Option<Self> {
        if !matches!(params.pixels, PixelFormat::Nv12 | PixelFormat::P010) {
            error!("Unexpected native NVENC pixel format [{:?}]", params.pixels);
            return None;
        }
        Some(Self {
            params: converter,
            config: params.config.clone(),
            pixels: params.pixels,
            hdr_metadata: params.hdr_metadata,
            encoder: None,
            converter: None,
        })
    }

    fn start(&mut self) -> Option<()> {
        let has_rtx_hdr = self.config.has_rtx_hdr;
        let converter = GlConverter::new(self.params, has_rtx_hdr)?;
        let converter = self.converter.insert(converter);
        let stream = &converter.stream;
        let encoder = nvenc::Encoder::new_cuda(stream.primary.raw, stream.raw);
        let is_started = self.encoder.insert(encoder).start(&EncodeParams {
            config: &self.config,
            pixels: self.pixels,
            color: self.params.color,
            hdr_metadata: self.hdr_metadata,
        });
        if !is_started {
            return None;
        }
        let format = if self.pixels == PixelFormat::P010 {
            sys::AV_PIX_FMT_P010LE
        } else {
            sys::AV_PIX_FMT_NV12
        };
        converter.set_target((self.config.width, self.config.height), format)?;
        info!("NvEnc: experimental native CUDA backend initialized");
        Some(())
    }
}

impl Converter for NvencConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let (buffer, pitch) = self.encoder.as_ref()?.get_input_buffer();
        let colors = buffer + (pitch * self.config.height as usize) as u64;
        (self.converter.as_mut()?).convert(image, [(buffer, pitch), (colors, pitch)])
    }
}

impl NvencInput for NvencConverter {
    fn initialize(&mut self) -> bool {
        self.start().is_some()
    }

    fn get_encoder(&mut self) -> &mut nvenc::Encoder {
        self.encoder.as_mut().expect("initialized before")
    }

    fn close(&mut self) -> bool {
        self.encoder.as_mut().is_none_or(nvenc::Encoder::finish)
    }
}

/// A picture for the kernels to read
pub struct Texture {
    primary: Arc<Primary>,
    size: (i32, i32),
    array: *mut c_void,
    /// For the picture at its own size, and for scaling it
    point: u64,
    linear: u64,
}

unsafe impl Send for Texture {}
unsafe impl Sync for Texture {}

impl Texture {
    pub fn new(primary: &Arc<Primary>, size: (i32, i32)) -> Option<Self> {
        #[repr(C)]
        struct ArrayDescriptor {
            width: usize,
            height: usize,
            format: u32,
            channels: u32,
        }
        const UNSIGNED_INT8: u32 = 1;

        let _entered = primary.enter()?;
        let mut texture = Self {
            primary: primary.clone(),
            size,
            array: ptr::null_mut(),
            point: 0,
            linear: 0,
        };
        let descriptor = ArrayDescriptor {
            width: size.0 as usize,
            height: size.1 as usize,
            format: UNSIGNED_INT8,
            channels: 4,
        };
        let result = unsafe {
            (primary.api.create_array)(&mut texture.array, (&raw const descriptor).cast())
        };
        primary.check(result, "Couldn't allocate cuda array")?;
        texture.point = texture.create_sampler(0)?;
        texture.linear = texture.create_sampler(1)?;
        Some(texture)
    }

    fn create_sampler(&self, filter: u32) -> Option<u64> {
        /// CUDA_RESOURCE_DESC of an array
        #[repr(C)]
        struct ResourceDescriptor {
            kind: u32,
            array: *mut c_void,
            rest: [usize; 15],
            flags: u32,
        }
        /// Reads normalized values at coordinates in pixels
        #[repr(C)]
        #[derive(Default)]
        struct TextureDescriptor {
            address_modes: [u32; 3],
            filter: u32,
            flags: u32,
            max_anisotropy: u32,
            mipmap_filter: u32,
            mipmap: [f32; 3],
            border: [f32; 4],
            reserved: [i32; 12],
        }
        const CLAMP: u32 = 1;

        let resource = ResourceDescriptor {
            kind: 0,
            array: self.array,
            rest: [0; 15],
            flags: 0,
        };
        let descriptor = TextureDescriptor {
            address_modes: [CLAMP; 3],
            filter,
            ..TextureDescriptor::default()
        };
        let mut sampler = 0;
        let result = unsafe {
            (self.primary.api.create_texture)(
                &mut sampler,
                (&raw const resource).cast(),
                (&raw const descriptor).cast(),
                ptr::null(),
            )
        };
        (self.primary).check(result, "Couldn't create cuda texture")?;
        Some(sampler)
    }

    fn copy(&self, copy: &mut CudaCopy) -> Option<()> {
        copy.destination_type = CUDA_MEMORY_ARRAY;
        copy.destination_array = self.array;
        copy.width_in_bytes = self.size.0 as usize * 4;
        copy.height = self.size.1 as usize;
        let _entered = self.primary.enter()?;
        let result = unsafe { (self.primary.api.copy_2d)(copy) };
        self.primary.check(result, "Couldn't copy to cuda array")
    }

    fn copy_from_memory(&self, pixels: &[u8], row_pitch: usize) -> Option<()> {
        const HOST: u32 = 1;
        let row_size = self.size.0 as usize * 4;
        let size = row_pitch * (self.size.1 as usize - 1) + row_size;
        if row_pitch < row_size || pixels.len() < size {
            error!("The captured image is smaller than the display");
            return None;
        }
        let mut copy = CudaCopy::new();
        copy.source_type = HOST;
        copy.source_host = pixels.as_ptr().cast();
        copy.source_pitch = row_pitch;
        self.copy(&mut copy)
    }

    /// `pointer` is to packed pixels of the same size
    pub fn copy_from_device(&self, pointer: u64) -> Option<()> {
        let mut copy = CudaCopy::new();
        copy.source_type = CUDA_MEMORY_DEVICE;
        copy.source_device = pointer;
        copy.source_pitch = self.size.0 as usize * 4;
        self.copy(&mut copy)
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        let Some(_entered) = self.primary.enter() else {
            return;
        };
        let api = self.primary.api;
        for sampler in [self.point, self.linear] {
            if sampler != 0 {
                let result = unsafe { (api.destroy_texture)(sampler) };
                (self.primary).check(result, "Couldn't deallocate cuda texture");
            }
        }
        if !self.array.is_null() {
            let result = unsafe { (api.destroy_array)(self.array) };
            (self.primary).check(result, "Couldn't deallocate cuda array");
        }
    }
}

/// A function of our kernels
pub struct Kernel {
    primary: Arc<Primary>,
    module: *mut c_void,
    function: *mut c_void,
}

unsafe impl Send for Kernel {}

impl Kernel {
    pub fn load(primary: &Arc<Primary>, name: &CStr) -> Option<Self> {
        if KERNELS.is_empty() {
            error!("This build has no CUDA kernels");
            return None;
        }
        let _entered = primary.enter()?;
        let mut kernel = Self {
            primary: primary.clone(),
            module: ptr::null_mut(),
            function: ptr::null_mut(),
        };
        let api = primary.api;
        let result = unsafe { (api.load_module)(&mut kernel.module, KERNELS.as_ptr().cast()) };
        primary.check(result, "Couldn't load the CUDA kernels")?;
        let result =
            unsafe { (api.get_function)(&mut kernel.function, kernel.module, name.as_ptr()) };
        primary.check(result, "Couldn't find the CUDA kernel")?;
        Some(kernel)
    }

    /// # Safety
    /// The arguments have to be those of the function.
    pub unsafe fn launch(
        &self,
        stream: *mut c_void,
        grid: [u32; 2],
        block: [u32; 2],
        arguments: &mut [*mut c_void],
    ) -> Option<()> {
        let result = unsafe {
            (self.primary.api.launch_kernel)(
                self.function,
                grid[0],
                grid[1],
                1,
                block[0],
                block[1],
                1,
                0,
                stream,
                arguments.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        self.primary
            .check(result, "Couldn't launch the CUDA kernel")
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        if self.module.is_null() {
            return;
        }
        if let Some(_entered) = self.primary.enter() {
            let result = unsafe { (self.primary.api.unload_module)(self.module) };
            (self.primary).check(result, "Couldn't unload the CUDA kernels");
        }
    }
}

/// For pictures in memory or CUDA textures and an FFmpeg encoder
pub struct TextureConverter {
    params: ConverterParams,
    frame: Option<CudaFrame>,
    /// For pictures not in a texture yet, black before the first one
    texture: Option<Texture>,
    kernel: Option<Kernel>,
    stream: Option<Stream>,
}

/// As in the kernel
#[repr(C)]
#[derive(Clone, Copy)]
struct Viewport {
    size: [i32; 2],
    offset: [i32; 2],
}

impl TextureConverter {
    pub fn new(params: ConverterParams) -> Self {
        Self {
            params,
            frame: None,
            texture: None,
            kernel: None,
            stream: None,
        }
    }

    fn convert_texture(
        &self,
        texture: &Texture,
        scales: bool,
        viewport: Viewport,
        scale: f32,
    ) -> Option<()> {
        const BLOCK: u32 = 32;
        let (stream, kernel) = (self.stream.as_ref()?, self.kernel.as_ref()?);
        let _entered = stream.primary.enter()?;
        let [y, uv] = self.frame.as_ref()?.get_planes();
        let mut texture = if scales {
            texture.linear
        } else {
            texture.point
        };
        let (mut y, mut y_pitch) = (y.0, y.1 as u32);
        let (mut uv, mut uv_pitch) = (uv.0, uv.1 as u32);
        let mut scale = 1.0 / scale;
        let mut viewport = viewport;
        #[repr(C, align(16))]
        struct Matrix([[f32; 4]; 3]);
        let mut matrix = Matrix(self.params.color.get_matrix(true));
        // Two rows and columns at a time
        let grid = [
            (viewport.size[0] as u32 / 2).div_ceil(BLOCK),
            viewport.size[1] as u32 / 2,
        ];
        let mut arguments: [*mut c_void; 8] = [
            (&raw mut texture).cast(),
            (&raw mut y).cast(),
            (&raw mut uv).cast(),
            (&raw mut y_pitch).cast(),
            (&raw mut uv_pitch).cast(),
            (&raw mut scale).cast(),
            (&raw mut viewport).cast(),
            (&raw mut matrix).cast(),
        ];
        unsafe { kernel.launch(stream.raw, grid, [BLOCK, 1], &mut arguments) }
    }

    fn set_target(&mut self) -> Option<()> {
        let primary = &self.stream.as_ref()?.primary;
        let (width, height) = self.params.size;
        self.kernel = Some(Kernel::load(primary, c"convert_to_nv12")?);
        let texture = Texture::new(primary, self.params.size)?;
        let row_pitch = width as usize * 4;
        texture.copy_from_memory(&vec![0; row_pitch * height as usize], row_pitch)?;
        let frame = &self.frame.as_ref()?.frame;
        let whole = Viewport {
            size: [frame.width, frame.height],
            offset: [0, 0],
        };
        // Frames are green at first, also where the picture leaves bars
        let (_, scale) = gl::fit(self.params.size, (frame.width, frame.height));
        self.convert_texture(&texture, true, whole, scale)?;
        self.texture = Some(texture);
        Some(())
    }
}

impl Converter for TextureConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let image: &dyn std::any::Any = image;
        let own = self.texture.as_ref()?;
        let texture = match &image.downcast_ref::<LinuxImage>()?.content {
            Content::Empty => own,
            Content::Memory { data, row_pitch } => {
                own.copy_from_memory(data, *row_pitch)?;
                own
            }
            Content::Cuda(texture) => texture,
            Content::Surface(_) => {
                error!("This CUDA converter can't read surfaces");
                return None;
            }
        };
        let frame = &self.frame.as_ref()?.frame;
        let size = (frame.width, frame.height);
        let ([x, y, width, height], scale) = gl::fit(self.params.size, size);
        let viewport = Viewport {
            size: [width, height],
            offset: [x, y],
        };
        self.convert_texture(texture, self.params.size != size, viewport, scale)?;
        Some(Converted::default())
    }
}

impl AvcodecConverter for TextureConverter {
    fn initialize(&mut self) -> bool {
        self.stream = Primary::retain_first().and_then(Stream::new);
        self.stream.is_some()
    }

    fn create_device_context(
        &mut self,
        _derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        create_device_context()
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let Some((frame, format)) =
            (self.stream.as_ref()).and_then(|stream| CudaFrame::new(frame, frames, stream))
        else {
            return false;
        };
        self.frame = Some(frame);
        if format != sys::AV_PIX_FMT_NV12 {
            error!("Pictures in memory can only be converted to NV12 with CUDA");
            return false;
        }
        self.set_target().is_some()
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        &mut self.frame.as_mut().expect("set before").frame
    }
}

impl Drop for TextureConverter {
    fn drop(&mut self) {
        // The texture can still be read
        if let Some(stream) = &self.stream
            && let Some(_entered) = stream.primary.enter()
        {
            stream.synchronize();
        }
    }
}
