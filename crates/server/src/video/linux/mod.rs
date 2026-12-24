//! Screen capture and encoder inputs on Linux

use std::sync::Arc;

use log::error;

use super::backend::{Color, Image, Pixels};
use super::ffmpeg::{self, sys};
use crate::linux_capture::{Cursor, GammaLut, Surface};
use egl::Context;
use gl::Scaler;

pub mod cuda;
mod display;
mod dmabuf;
mod egl;
mod gl;
pub(super) mod host;
#[cfg(feature = "pyrowave")]
mod pyrowave;
#[cfg(feature = "pyrowave")]
mod pyrowave_hdr;
mod rtx_hdr;
mod snapshot;
mod sources;
mod truehdr;
mod vaapi;
#[cfg(any(feature = "vulkan", feature = "pyrowave"))]
mod vulkan;
#[cfg(feature = "vulkan")]
mod vulkan_video;

pub use display::{find_importable_dmabufs, get_render_device, is_managed_capture_running};
pub use rtx_hdr::update_settings as update_rtx_hdr_settings;
pub use sources::{
    get_display_names, get_display_names_for_restore, is_gamescope_selected, select_capture,
};

/// A picture of the screen
#[derive(Default)]
pub struct LinuxImage {
    pub content: Content,
}

#[derive(Default)]
pub enum Content {
    /// Black
    #[default]
    Empty,
    Memory {
        /// BGRA
        data: Vec<u8>,
        row_pitch: usize,
    },
    Surface(SurfaceContent),
    Cuda(cuda::Texture),
}

pub struct SurfaceContent {
    /// Different for every captured frame, so that encoders import it once
    pub token: u64,
    pub surface: Surface,
    /// Whether the colors are HDR10, else SDR
    pub is_pq: bool,
    /// Not blended yet, in the coordinates of the surface
    pub cursor: Option<Cursor>,
    pub gamma: Arc<GammaLut>,
}

impl Image for LinuxImage {
    fn get_pixels(&self) -> Option<Pixels<'_>> {
        match &self.content {
            Content::Memory { data, row_pitch } => Some(Pixels {
                data,
                row_pitch: *row_pitch,
            }),
            _ => None,
        }
    }
}

/// What the converters of a display have in common
#[derive(Clone, Copy)]
pub struct ConverterParams {
    /// Of the picture
    size: (i32, i32),
    /// Where the picture is in surfaces
    offset: (i32, i32),
    color: Color,
}

impl ConverterParams {
    fn create_scaler(
        &self,
        context: &Arc<Context>,
        out_size: (i32, i32),
        depth: i32,
    ) -> Option<Scaler> {
        Scaler::new(
            context,
            self.size,
            out_size,
            depth,
            &self.color.get_matrix(true),
        )
    }
}

struct Components {
    /// Bits of each
    depth: i32,
    /// Bytes from one luma value to the next
    step: i32,
}

fn get_components(format: sys::AVPixelFormat) -> Option<Components> {
    let descriptor = unsafe { sys::av_pix_fmt_desc_get(format).as_ref() }?;
    let [component, ..] = descriptor.comp;
    Some(Components {
        depth: component.depth,
        step: component.step,
    })
}

/// Takes a buffer from the pool for the frame if it has none, and tells its software format
fn prepare_frame(
    mut frame: ffmpeg::Frame,
    frames: Option<&ffmpeg::Buffer>,
) -> Option<(ffmpeg::Frame, sys::AVPixelFormat)> {
    let frames = frames?.as_ptr();
    if frame.buf[0].is_null() {
        let result = unsafe { sys::av_hwframe_get_buffer(frames, &mut *frame, 0) };
        if result != 0 {
            error!("Couldn't get hwframe: {}", ffmpeg::describe_error(result));
            return None;
        }
    }
    let format = unsafe { (*(*frames).data.cast::<sys::AVHWFramesContext>()).sw_format };
    Some((frame, format))
}
