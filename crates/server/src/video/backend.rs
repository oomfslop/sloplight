//! What the screen capture and the encoder inputs of a platform implement.
//!
//! The capture thread runs [`Display::capture`] and owns the [`ImagePool`]. An encode thread per
//! session holds the display, makes its encoder input from it and converts the images it is sent.

use std::any::Any;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;

#[cfg(windows)]
use crate::amf;
#[cfg(any(windows, target_os = "linux"))]
use crate::nvenc;

use super::ffmpeg::{self, sys};

/// Where the images of an encoder are
#[allow(dead_code, reason = "each platform has some of them")]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    System,
    Vaapi,
    Dxgi,
    Cuda,
    VideoToolbox,
    Vulkan,
}

#[allow(dead_code, reason = "each platform has some of them")]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Yuv420p,
    Yuv420p10,
    Nv12,
    P010,
    Ayuv,
    /// 10 bits in the high bits of 16
    Yuv444p16,
    Y410,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFormat {
    H264,
    Hevc,
    Av1,
    Pyrowave,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colorspace {
    Rec601,
    Rec709,
    Bt2020Sdr,
    /// With the PQ transfer function, HDR
    Bt2020,
}

/// What the converted images are encoded as
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub colorspace: Colorspace,
    pub is_full_range: bool,
    pub bit_depth: u32,
}

impl Color {
    /// The rows that make Y, U and V from RGB of 0 to 1, with an offset in the last column. The
    /// results are 0 to 1 if `is_unorm`, else code values to truncate.
    #[cfg(not(target_os = "macos"))]
    pub fn get_matrix(&self, is_unorm: bool) -> [[f32; 4]; 3] {
        let (red, blue) = match self.colorspace {
            Colorspace::Rec601 => (0.299, 0.114),
            Colorspace::Rec709 => (0.2126, 0.0722),
            Colorspace::Bt2020Sdr | Colorspace::Bt2020 => (0.2627, 0.0593),
        };
        let green = 1.0 - red - blue;

        let maximum = f64::from((1 << self.bit_depth) - 1);
        let step = f64::from(1 << (self.bit_depth - 8));
        let (mut luma, mut luma_offset, mut chroma, mut chroma_offset) = if self.is_full_range {
            (maximum, 0.0, maximum, 128.0 * step)
        } else {
            (219.0 * step, 16.0 * step, 224.0 * step, 128.0 * step)
        };
        if is_unorm {
            luma /= maximum;
            luma_offset /= maximum;
            chroma /= maximum;
            chroma_offset /= maximum;
        } else {
            luma_offset += 0.5;
            chroma_offset += 0.5;
        }

        [
            [red * luma, green * luma, blue * luma, luma_offset],
            [
                -0.5 * red / (1.0 - blue) * chroma,
                -0.5 * green / (1.0 - blue) * chroma,
                0.5 * chroma,
                chroma_offset,
            ],
            [
                0.5 * chroma,
                -0.5 * green / (1.0 - red) * chroma,
                -0.5 * blue / (1.0 - red) * chroma,
                chroma_offset,
            ],
        ]
        .map(|row| row.map(|value| value as f32))
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrMetadata {
    /// RGB, in 1/50000
    pub primaries: [[u16; 2]; 3],
    pub white: [u16; 2],
    /// nits
    pub max_display_luminance: u16,
    /// 1/10000 nit
    pub min_display_luminance: u16,
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
    pub max_full_frame_luminance: u16,
}

impl HdrMetadata {
    /// As SS_HDR_METADATA
    pub fn to_bytes(self) -> [u8; 26] {
        unsafe { std::mem::transmute(self) }
    }
}

/// The LUID of a GPU
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdapterId {
    pub high: i32,
    pub low: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rational {
    pub numerator: i32,
    pub denominator: i32,
}

/// The stream a client asked for
#[derive(Clone, Debug)]
pub struct StreamConfig {
    pub width: i32,
    pub height: i32,
    pub framerate: i32,
    /// The exact rate in 1/100 fps, 0 if it's `framerate`
    pub framerate_x100: i32,
    pub bitrate_kbps: i32,
    pub slices_per_frame: i32,
    /// 0 for up to the encoder
    pub reference_frames: i32,
    pub format: VideoFormat,
    pub is_ten_bit: bool,
    pub is_yuv444: bool,
    /// Encodes SDR also when the display is in HDR mode
    pub forces_sdr: bool,
    /// Ten bits were chosen for SDR
    pub prefers_ten_bit_sdr: bool,
    /// Converts an SDR display to HDR
    pub has_rtx_hdr: bool,
    pub has_intra_refresh: bool,
    #[cfg_attr(target_os = "linux", expect(dead_code))]
    pub is_vrr_low_latency: bool,
    /// Doesn't spend more bits on still areas than the eye can tell
    pub is_efficient: bool,
    /// An encoder of this capture reads images after others were captured
    pub needs_stable_images: bool,
    /// Empty unless the display is the atlas of the client's desk
    pub desk_client: String,
}

/// Where the picture is on the desktop
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Geometry {
    pub offset_x: i32,
    pub offset_y: i32,
    pub env_width: i32,
    pub env_height: i32,
    pub env_logical_width: i32,
    pub env_logical_height: i32,
    pub width: i32,
    pub height: i32,
    pub logical_width: i32,
    pub logical_height: i32,
}

/// The desktop pointer input is mapped to while the capture goes on
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputGeometry {
    /// Of the capture, higher for a later one
    pub generation: u64,
    /// Of the change within the generation
    pub sequence: u64,
    pub is_valid: bool,
    pub offset_x: i32,
    pub offset_y: i32,
    pub desktop_width: i32,
    pub desktop_height: i32,
}

/// A captured picture the capture fills while it's a [`FreeImage`] and encoders then only read.
///
/// Images are reused, so a cache keyed by one must not hold a `Weak` of it: give the resource
/// it depends on a token of its own instead.
pub trait Image: Any + Send + Sync {
    /// BGRA pixels, None unless they are in memory
    fn get_pixels(&self) -> Option<Pixels<'_>> {
        None
    }

    /// Whether encoders open it on devices of their own. Such images are freed only after all
    /// encoders of the display are.
    fn is_shared_with_devices(&self) -> bool {
        false
    }
}

pub struct Pixels<'a> {
    pub data: &'a [u8],
    pub row_pitch: usize,
}

type Images = Arc<Mutex<Vec<Arc<dyn Image>>>>;

/// The images of one capture that go around between it and the encoders
#[derive(Clone, Default)]
pub struct ImagePool(Images);

impl ImagePool {
    /// Adds an image, for the capture to fill first
    pub fn add(&self, image: Box<dyn Image>) -> FreeImage {
        FreeImage {
            image: Some(image.into()),
            pool: self.0.clone(),
        }
    }

    /// Takes the image that was free last, None while all are in use
    pub fn take_free(&self) -> Option<FreeImage> {
        let mut images = self.0.lock();
        let index = images
            .iter()
            .rposition(|image| Arc::strong_count(image) == 1)?;
        Some(FreeImage {
            image: Some(images.remove(index)),
            pool: self.0.clone(),
        })
    }

    /// How many images there are and how many of them are in use, without those taken
    pub fn count(&self) -> (usize, usize) {
        let images = self.0.lock();
        let used = images
            .iter()
            .filter(|image| Arc::strong_count(image) > 1)
            .count();
        (images.len(), used)
    }

    /// Drops the free images that were unused for the longest time
    pub fn trim(&self, mut count: usize) {
        self.0.lock().retain(|image| {
            let is_kept = count == 0 || Arc::strong_count(image) > 1;
            count -= usize::from(!is_kept);
            is_kept
        });
    }

    pub fn take_all(&self) -> Vec<Arc<dyn Image>> {
        std::mem::take(&mut self.0.lock())
    }
}

/// An image nothing else uses. It returns to its pool when dropped.
pub struct FreeImage {
    image: Option<Arc<dyn Image>>,
    pool: Images,
}

impl FreeImage {
    pub fn get(&self) -> &dyn Image {
        &**self.image.as_ref().expect("only taken by share and drop")
    }

    /// The image to fill, None if it's not a `T`
    #[allow(dead_code, reason = "for backends in Rust")]
    pub fn get_mut<T: Image>(&mut self) -> Option<&mut T> {
        let image: &mut dyn Any = Arc::get_mut(self.image.as_mut()?)?;
        image.downcast_mut()
    }

    /// Ends the writing; the image is free again once nothing holds it
    pub fn share(mut self) -> Arc<dyn Image> {
        let image = self.image.take().expect("only taken here and on drop");
        self.pool.lock().push(image.clone());
        image
    }
}

impl Drop for FreeImage {
    fn drop(&mut self) {
        if let Some(image) = self.image.take() {
            self.pool.lock().push(image);
        }
    }
}

/// An image at the time it was captured. The same image can come again in a later frame.
#[derive(Clone)]
pub struct Frame {
    pub image: Arc<dyn Image>,
    pub captured_at: Option<Instant>,
    /// When the server got it
    pub processed_at: Option<Instant>,
    /// Stands for a picture the capture doesn't have yet
    pub is_placeholder: bool,
}

/// Takes the frames of a running capture. It breaks once the capture has to end.
pub trait FrameSink: Send {
    fn has_cursor(&self) -> bool;

    /// Waits for a free image, None once the capture has to end
    fn pull(&mut self) -> Option<FreeImage>;

    fn push(&mut self, frame: Frame) -> ControlFlow<()>;

    /// Called while there is no new frame, so that it can break
    fn report_idle(&mut self) -> ControlFlow<()>;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureEnd {
    /// The sink ended it
    Stopped,
    /// The display has to be opened again
    Reinit,
    Failed,
}

/// What an encoder input is made for
pub struct EncodeParams<'a> {
    pub config: &'a StreamConfig,
    pub pixels: PixelFormat,
    pub color: Color,
    /// Of an HDR color
    pub hdr_metadata: Option<HdrMetadata>,
}

/// An opened display. The capture thread opens another one only after all encode threads let go
/// of it, which they do after dropping what they made from it. So neither that nor images may
/// keep the display itself alive.
///
/// Failures are logged where they happen.
pub trait Display: Send + Sync {
    fn get_geometry(&self) -> Geometry;

    /// Set by captures that go on when the desktop around the display changes
    fn get_input_geometry(&self) -> Option<InputGeometry> {
        None
    }

    /// The compositor's name of the output for touch input, empty for none
    fn get_input_output(&self) -> &str {
        ""
    }

    fn get_refresh_rate(&self) -> Option<Rational> {
        None
    }

    fn get_adapter(&self) -> Option<AdapterId> {
        None
    }

    fn is_hdr(&self) -> bool {
        false
    }

    fn get_hdr_metadata(&self) -> Option<HdrMetadata> {
        None
    }

    /// Called from any thread, also while the capture runs
    fn create_image(&self) -> Option<Box<dyn Image>>;

    /// Makes an image without a picture encodable. Called from any thread.
    fn fill_placeholder(&self, image: &mut dyn Image) -> bool;

    /// Captures on this thread until the sink breaks or the display can't go on
    fn capture(&self, sink: &mut dyn FrameSink) -> CaptureEnd;

    /// Whether frames come when the source has them, not at the rate of the client
    fn is_event_driven(&self) -> bool {
        false
    }

    /// Captures a frame even if nothing changed. Also called by the sink.
    fn request_refresh(&self) {}

    /// Wakes a capture that waits for anything but its sink. Must not block.
    fn request_stop(&self) {}

    /// Called once the capture ended with [`CaptureEnd::Reinit`]
    fn prepare_for_reinit(&self) {}

    /// Applies the metadata change that ended the capture once its encoders are gone, so that it
    /// can go on. False to open the display again.
    fn commit_pending_metadata(&self) -> bool {
        false
    }

    /// Whether the GPU of the display encodes this with FFmpeg's codec, or the native one of
    /// that name
    #[cfg_attr(not(windows), allow(dead_code))]
    fn is_codec_supported(&self, _codec: &str, _config: &StreamConfig) -> bool {
        true
    }

    fn create_avcodec_input(&self, params: &EncodeParams) -> Option<AvcodecInput>;

    #[cfg(any(windows, target_os = "linux"))]
    fn create_nvenc_input(&self, _params: &EncodeParams) -> Option<Box<dyn NvencInput>> {
        None
    }

    #[cfg(windows)]
    fn create_amf_input(&self, _params: &EncodeParams) -> Option<Box<dyn AmfInput>> {
        None
    }

    fn create_pyrowave_encoder(
        &self,
        _params: &PyrowaveParams,
    ) -> Option<Box<dyn PyrowaveEncoder>> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Converted {
    /// Nothing new to encode: the image held a picture that was converted before
    pub is_repeat: bool,
    /// Those of the picture when it's newer than the frame
    pub captured_at: Option<Instant>,
    pub processed_at: Option<Instant>,
}

/// Converts images to what an encoder reads. It's made on one thread, but can be initialized and
/// dropped on another.
pub trait Converter: Send {
    /// None if it failed
    fn convert(&mut self, image: &dyn Image) -> Option<Converted>;
}

pub enum AvcodecInput {
    /// The images have pixels the CPU converts
    Memory,
    Gpu(Box<dyn AvcodecConverter>),
}

/// The GPU input of an FFmpeg encoder, whose methods are called in this order
pub trait AvcodecConverter: Converter {
    /// Does what enters the driver, which making it must not
    fn initialize(&mut self) -> bool {
        true
    }

    /// Like that of the display, on the thread that initializes it
    #[cfg_attr(not(windows), allow(dead_code))]
    fn is_codec_supported(&self, _codec: &str, _config: &StreamConfig) -> bool {
        true
    }

    /// The AVHWDeviceContext, from which FFmpeg derives one of the other type if there is any
    fn create_device_context(
        &mut self,
        derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer>;

    fn init_frames_context(&mut self, _frames: &mut sys::AVHWFramesContext) {}

    /// Changes the options an encoder is opened with
    fn init_codec_options(
        &mut self,
        _context: &mut sys::AVCodecContext,
        _options: &mut *mut sys::AVDictionary,
    ) {
    }

    /// Takes the frame `convert` has to fill
    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool;

    fn get_frame(&mut self) -> &mut sys::AVFrame;
}

/// The input of the native NVIDIA encoder
#[cfg(any(windows, target_os = "linux"))]
pub trait NvencInput: Converter {
    /// Creates the encoder
    fn initialize(&mut self) -> bool;

    fn get_encoder(&mut self) -> &mut nvenc::Encoder;

    /// False if the driver may still use its resources: it must be leaked then
    fn close(&mut self) -> bool {
        true
    }
}

/// The input of the native AMD encoder
#[cfg(windows)]
pub trait AmfInput: Converter {
    /// Does what enters the driver, which making it must not, and creates the encoder
    fn initialize(&mut self) -> Result<(), amf::Failure>;

    fn get_encoder(&mut self) -> &mut amf::Encoder;
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PyrowaveParams {
    pub width: i32,
    pub height: i32,
    pub is_yuv444: bool,
    pub color: Color,
    pub has_rtx_hdr: bool,
    pub framerate: i32,
    /// Without what audio and control take
    pub bitrate_kbps: i32,
    /// Frames packets with their lengths, not as records
    pub is_length_prefixed: bool,
    pub packet_size: i32,
    pub critical_fec_percentage: i32,
    pub min_parity_shards: usize,
}

#[cfg_attr(
    any(target_os = "macos", all(windows, not(feature = "pyrowave"))),
    allow(dead_code, reason = "nothing encodes it")
)]
pub enum PyrowaveFrame {
    Encoded {
        /// Through the coarsest wavelet level, 0 if the framing doesn't tell
        critical_bytes: usize,
    },
    /// Not worth its bits, the next one can be
    Skipped,
    Failed,
}

/// Encodes PyroWave, where every frame is intra coded
pub trait PyrowaveEncoder: Send {
    /// Replaces `output`. It can hold the image until the GPU is done with it.
    fn encode(&mut self, image: &Arc<dyn Image>, output: &mut Vec<u8>) -> PyrowaveFrame;

    fn set_bitrate(&mut self, bitrate_kbps: i32);

    /// Earns the bits of a frame about to be encoded, a repeated one too
    fn start_frame(&mut self, at: Instant);
}
