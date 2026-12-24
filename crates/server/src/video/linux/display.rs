use std::ffi::c_void;
use std::fs::File;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use log::{error, info, warn};
use parking_lot::Mutex;

use super::cuda::{self, NvencConverter, Primary, SurfaceConverter, Texture, TextureConverter};
use super::egl::{self, Context};
use super::gl::Importer;
#[cfg(feature = "pyrowave")]
use super::pyrowave::PyrowaveConverter;
use super::truehdr;
use super::vaapi::{self, VaapiConverter};
#[cfg(feature = "vulkan")]
use super::vulkan_video::VulkanConverter;
use super::{Content, ConverterParams, LinuxImage, SurfaceContent};
use crate::linux_capture::{
    self, Bitmap, Config, Cursor, Frames, GammaLut, Source, Status, SurfaceFrame, SurfaceTarget,
    blend_cursor,
};
use crate::settings;
use crate::video::backend::{
    AvcodecInput, CaptureEnd, Display, EncodeParams, FrameSink, Geometry, HdrMetadata, Image,
    Memory, NvencInput, StreamConfig,
};
#[cfg(feature = "pyrowave")]
use crate::video::backend::{PyrowaveEncoder, PyrowaveParams};
use crate::video::probe::get_modes;

/// Finds which of these formats the encoder can import from a compositor, None without EGL
///
/// # Safety
/// It's a valid `wl_display`.
pub unsafe fn find_importable_dmabufs(
    memory: Memory,
    wayland_display: *mut c_void,
    fourccs: &[u32],
) -> Option<Vec<(u32, Vec<u64>)>> {
    let display = unsafe { egl::Display::open_wayland(wayland_display) }?;
    // That of the compositor, other GPUs of the machine may be idle
    let is_nvidia = display.is_nvidia();
    if is_nvidia {
        info!("[pipewire] NVIDIA Wayland EGL device detected - DMA-BUF will be enabled for CUDA");
    } else {
        info!("[pipewire] Non-NVIDIA Wayland EGL device detected - CUDA will use memory buffers");
    }
    let can_import = match memory {
        Memory::Vaapi | Memory::Vulkan => true,
        // CUDA can't import the buffers of another GPU
        Memory::Cuda => is_nvidia && cuda::IS_AVAILABLE,
        _ => false,
    };
    if !can_import {
        return Some(Vec::new());
    }
    Some(display.get_dmabuf_modifiers(fourccs))
}

/// Copies surfaces to memory
struct Reader {
    context: Arc<Context>,
    importer: Importer,
}

pub struct LinuxDisplay {
    memory: Memory,
    source: Source,
    /// Whether images are surfaces for the encoder to import
    encodes_surfaces: bool,
    /// Uses the Wayland display or the renderer of the capture
    reader: Option<Mutex<Reader>>,
    token: AtomicU64,
    gamma: Mutex<Arc<GammaLut>>,
    /// Of the surfaces, which can only change between runs of the capture
    is_pq: AtomicBool,
    /// Of images for NvFBC
    primary: Option<Arc<Primary>>,
    capture: linux_capture::Display,
}

// The Wayland display is only used through EGL
unsafe impl Send for LinuxDisplay {}
unsafe impl Sync for LinuxDisplay {}

impl LinuxDisplay {
    pub fn open(
        source: Source,
        memory: Memory,
        name: &str,
        config: &StreamConfig,
    ) -> Option<Arc<dyn Display>> {
        let config = Config::for_stream(memory, name, config);
        let capture = linux_capture::open(source, &config)?;
        let info = &capture.info;
        let encodes_surfaces = match source {
            Source::Portal | Source::Kwin | Source::Gamescope => info.has_importable_surfaces,
            Source::X11 | Source::Nvfbc => false,
            Source::Black | Source::Probe => match memory {
                Memory::System => false,
                Memory::Cuda => cuda::IS_AVAILABLE,
                _ => true,
            },
            Source::Wlr => match memory {
                Memory::System => false,
                Memory::Cuda => cuda::IS_AVAILABLE,
                _ => true,
            },
            Source::Kms => match memory {
                Memory::Vaapi => {
                    let hevc_mode = get_modes().hevc;
                    let can_encode = (info.renderer.as_ref()).is_some_and(|renderer| {
                        vaapi::can_encode(std::os::fd::AsFd::as_fd(renderer), hevc_mode)
                    });
                    if !can_encode {
                        warn!(
                            "Monitor {name} doesn't support hardware encoding. Reverting back to GPU -> RAM -> GPU"
                        );
                    }
                    can_encode
                }
                Memory::Cuda => {
                    if !cuda::IS_AVAILABLE {
                        warn!(
                            "Attempting to use NVENC without CUDA support. Reverting back to GPU -> RAM -> GPU"
                        );
                    }
                    cuda::IS_AVAILABLE
                }
                memory => memory == Memory::Vulkan,
            },
        };
        let reader = if encodes_surfaces || !matches!(source, Source::Wlr | Source::Kms) {
            None
        } else {
            let display = match &info.renderer {
                Some(renderer) => egl::Display::open_gbm(renderer.try_clone().ok()?)?,
                None => unsafe { egl::Display::open_wayland(info.wayland_display.0) }?,
            };
            Some(Mutex::new(Reader {
                context: Arc::new(Context::new(&display)?),
                importer: Importer::default(),
            }))
        };
        Some(Arc::new(Self {
            memory,
            source,
            encodes_surfaces,
            reader,
            token: AtomicU64::new(0),
            gamma: Mutex::default(),
            is_pq: AtomicBool::new(false),
            primary: (source == Source::Nvfbc)
                .then(Primary::retain_first)
                .flatten(),
            capture,
        }))
    }

    fn get_converter_params(&self, params: &EncodeParams) -> ConverterParams {
        let info = &self.capture.info;
        ConverterParams {
            size: (info.geometry.width, info.geometry.height),
            offset: info.image_offset,
            color: params.color,
        }
    }

    /// Copies the pixels of the picture from the surface, and returns the bytes between their rows
    fn read(
        &self,
        reader: &Mutex<Reader>,
        frame: &SurfaceFrame,
        pixels: &mut Vec<u8>,
    ) -> Option<usize> {
        let Reader { context, importer } = &mut *reader.lock();
        let _current = context.enter()?;
        let source = if self.source == Source::Kms {
            importer.import(context, &frame.surface)?
        } else {
            super::gl::SourceTexture::import(context, &frame.surface)?
        };
        let Geometry { width, height, .. } = self.capture.info.geometry;
        source.read(self.capture.info.image_offset, (width, height), pixels)?;
        drop(source);
        let row_pitch = width as usize * 4;
        if let Some(cursor) = frame.cursor {
            let mut image = Bitmap {
                pixels: &mut **pixels,
                width: width as usize,
                height: height as usize,
                row_pitch,
            };
            let source = Bitmap {
                pixels: &*cursor.pixels,
                width: cursor.source_width as usize,
                height: cursor.source_height as usize,
                row_pitch: cursor.source_width as usize * 4,
            };
            let (x, y) = frame.image_offset;
            blend_cursor(&mut image, &source, cursor.x - x, cursor.y - y);
        }
        Some(row_pitch)
    }

    /// The ramps, shared by the images they didn't change between
    fn get_gamma(&self, gamma: Option<&GammaLut>) -> Arc<GammaLut> {
        let mut current = self.gamma.lock();
        let serial = gamma.map_or(0, |gamma| gamma.serial);
        if current.serial != serial {
            *current = Arc::new(gamma.cloned().unwrap_or_default());
        }
        current.clone()
    }
}

/// Takes the pixels from the cursor the image had before if they are the same
fn copy_cursor(cursor: &Cursor, previous: Option<Cursor>) -> Cursor {
    let pixels = match previous {
        Some(previous) if previous.serial == cursor.serial => previous.pixels,
        _ => cursor.pixels.clone(),
    };
    Cursor { pixels, ..*cursor }
}

impl SurfaceTarget for LinuxDisplay {
    fn keeps_surfaces(&self) -> bool {
        self.reader.is_none()
    }

    fn fill(&self, image: &mut LinuxImage, frame: SurfaceFrame) -> Status {
        if let Some(reader) = &self.reader {
            let mut data = match mem::take(&mut image.content) {
                Content::Memory { data, .. } => data,
                _ => Vec::new(),
            };
            image.content = match self.read(reader, &frame, &mut data) {
                Some(row_pitch) => Content::Memory { data, row_pitch },
                None if self.source == Source::Kms => return Status::Error,
                None => return Status::Reinit,
            };
            return Status::Ok;
        }
        let previous = match mem::take(&mut image.content) {
            Content::Surface(content) => content.cursor,
            _ => None,
        };
        image.content = Content::Surface(SurfaceContent {
            token: self.token.fetch_add(1, Ordering::Relaxed),
            surface: frame.surface,
            is_pq: self.is_pq.load(Ordering::Relaxed),
            cursor: frame.cursor.map(|cursor| copy_cursor(cursor, previous)),
            gamma: self.get_gamma(frame.gamma),
        });
        Status::Ok
    }
}

/// How many captures of managed virtual displays run
static MANAGED_CAPTURES: AtomicU32 = AtomicU32::new(0);

#[unsafe(no_mangle)]
extern "C" fn rust_linux_capture_is_managed() -> bool {
    MANAGED_CAPTURES.load(Ordering::Relaxed) != 0
}

struct ManagedCapture;

impl ManagedCapture {
    fn new() -> Self {
        MANAGED_CAPTURES.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for ManagedCapture {
    fn drop(&mut self) {
        MANAGED_CAPTURES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Display for LinuxDisplay {
    fn get_geometry(&self) -> Geometry {
        self.capture.info.geometry
    }

    fn get_input_output(&self) -> &str {
        &self.capture.info.output_name
    }

    fn is_hdr(&self) -> bool {
        self.capture.source.is_hdr()
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        self.capture.source.get_hdr_metadata()
    }

    fn create_image(&self) -> Option<Box<dyn Image>> {
        let mut image = Box::<LinuxImage>::default();
        if let Some(primary) = &self.primary {
            let Geometry { width, height, .. } = self.capture.info.geometry;
            image.content = Content::Cuda(Texture::new(primary, (width, height))?);
        } else if self.source == Source::Black {
            self.fill_placeholder(&mut *image);
        }
        Some(image)
    }

    fn fill_placeholder(&self, image: &mut dyn Image) -> bool {
        // GPU encoders know that these are black
        if self.has_gpu_input() {
            return true;
        }
        let Geometry { width, height, .. } = self.capture.info.geometry;
        let row_pitch = width as usize * 4;
        let image: &mut dyn std::any::Any = image;
        let Some(image) = image.downcast_mut::<LinuxImage>() else {
            return false;
        };
        image.content = Content::Memory {
            data: vec![0; row_pitch * height as usize],
            row_pitch,
        };
        true
    }

    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd {
        self.is_pq.store(self.is_hdr(), Ordering::Relaxed);
        let _managed = self.is_event_driven().then(ManagedCapture::new);
        match self.capture.source.run(&Frames::new(sink, self)) {
            Status::Ok | Status::Timeout | Status::Interrupted => CaptureEnd::Stopped,
            Status::Reinit => CaptureEnd::Reinit,
            Status::Error => CaptureEnd::Failed,
        }
    }

    fn is_event_driven(&self) -> bool {
        self.capture.source.is_event_driven()
    }

    fn request_refresh(&self) {
        self.capture.source.request_refresh();
    }

    fn commit_pending_metadata(&self) -> bool {
        self.capture.source.commit_pending_metadata()
    }

    fn is_codec_supported(&self, _codec: &str, config: &StreamConfig) -> bool {
        !self.capture.info.refuses_hdr || !config.is_ten_bit || config.forces_sdr
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput> {
        let converter = self.get_converter_params(params);
        let info = &self.capture.info;
        if params.config.has_rtx_hdr {
            if !truehdr::IS_AVAILABLE {
                error!("RTX HDR is unavailable in this build");
                return None;
            }
            if self.memory != Memory::Cuda || !self.encodes_surfaces {
                error!(
                    "RTX HDR requires an SDR capture source and a CUDA/GL NVIDIA encoder on Linux."
                );
                return None;
            }
        }
        Some(match self.memory {
            Memory::Vaapi => {
                let renderer = info.renderer.as_ref().filter(|_| self.encodes_surfaces);
                let node = match renderer {
                    Some(renderer) => renderer.try_clone().ok()?.into(),
                    None => open_node(Path::new(&get_render_device()))?,
                };
                AvcodecInput::Gpu(Box::new(VaapiConverter::new(converter, node)))
            }
            #[cfg(feature = "vulkan")]
            Memory::Vulkan if self.encodes_surfaces => AvcodecInput::Gpu(Box::new(
                VulkanConverter::new(converter, &info.renderer_path),
            )),
            Memory::Cuda if self.encodes_surfaces => {
                AvcodecInput::Gpu(Box::new(SurfaceConverter::new(converter, params.config)))
            }
            Memory::Cuda if cuda::IS_AVAILABLE => {
                AvcodecInput::Gpu(Box::new(TextureConverter::new(converter)))
            }
            _ => AvcodecInput::Memory,
        })
    }

    #[cfg(feature = "pyrowave")]
    fn create_pyrowave_encoder(&self, params: &PyrowaveParams) -> Option<Box<dyn PyrowaveEncoder>> {
        let info = &self.capture.info;
        let node = if info.renderer_path.is_empty() {
            get_render_device()
        } else {
            info.renderer_path.clone()
        };
        let size = (info.geometry.width, info.geometry.height);
        let converter =
            PyrowaveConverter::new(params, node, size, info.image_offset, self.is_hdr())?;
        Some(Box::new(converter))
    }

    fn create_nvenc_input(&self, params: &EncodeParams) -> Option<Box<dyn NvencInput>> {
        // FFmpeg's encoder is used for others
        if self.memory != Memory::Cuda
            || !self.encodes_surfaces
            || !matches!(self.source, Source::Kms | Source::Black | Source::Probe)
        {
            return None;
        }
        if params.config.has_rtx_hdr && !truehdr::IS_AVAILABLE {
            error!("RTX HDR is unavailable in this build");
            return None;
        }
        let converter = NvencConverter::new(self.get_converter_params(params), params)?;
        Some(Box::new(converter))
    }
}

impl LinuxDisplay {
    /// As opposed to what [`AvcodecInput::Memory`] is for
    fn has_gpu_input(&self) -> bool {
        match self.memory {
            Memory::Vaapi => true,
            Memory::Vulkan => self.encodes_surfaces,
            Memory::Cuda => cuda::IS_AVAILABLE,
            _ => false,
        }
    }
}

fn open_node(node: &Path) -> Option<File> {
    File::options()
        .read(true)
        .write(true)
        .open(node)
        .inspect_err(|e| error!("Couldn't open {}: {e}", node.display()))
        .ok()
}

/// The GPU to encode with
pub fn get_render_device() -> String {
    let configured = settings::get().video.adapter_name.to_str();
    if !configured.is_empty() {
        return configured;
    }
    super::sources::find_render_node_with_display().unwrap_or_else(|| "/dev/dri/renderD128".into())
}
