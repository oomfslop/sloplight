use std::ffi::c_int;

use ffmpeg_sys_next::*;
use moonlight_common::*;

use super::get_frame_colorspace;

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Default)]
pub struct FrameFormat {
    width: c_int,
    height: c_int,
    format: Option<AVPixelFormat>,
    color_range: Option<AVColorRange>,
    color_primaries: Option<AVColorPrimaries>,
    color_trc: Option<AVColorTransferCharacteristic>,
    colorspace: Option<AVColorSpace>,
    chroma_location: Option<AVChromaLocation>,
}

#[cfg(not(target_os = "linux"))]
impl FrameFormat {
    pub fn get(frame: &AVFrame) -> FrameFormat {
        FrameFormat {
            width: frame.width,
            height: frame.height,
            format: Some(get_frame_sw_pixel_format(frame)),
            color_range: Some(frame.color_range),
            color_primaries: Some(frame.color_primaries),
            color_trc: Some(frame.color_trc),
            colorspace: Some(frame.colorspace),
            chroma_location: Some(frame.chroma_location),
        }
    }
}

pub fn get_frame_sw_pixel_format(frame: &AVFrame) -> AVPixelFormat {
    // For hwaccel formats, we want to get the real underlying format
    match unsafe { frame.hw_frames_ctx.as_ref() } {
        Some(ctx) => unsafe { (*(*ctx).data.cast::<AVHWFramesContext>()).sw_format },
        None => unsafe { std::mem::transmute::<c_int, AVPixelFormat>(frame.format) },
    }
}

pub fn get_frame_bits_per_channel(frame: &AVFrame) -> c_int {
    // This assumes plane 0 is exclusively the Y component
    unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }.map_or(8, |d| d.comp[0].depth)
}

pub fn is_frame_full_range(frame: &AVFrame) -> bool {
    match frame.color_range {
        AVColorRange::AVCOL_RANGE_JPEG => true,
        AVColorRange::AVCOL_RANGE_MPEG => false,
        // If the color range is not populated, assume the encoder
        // is sending the color range that we requested.
        _ => true,
    }
}

pub fn get_frame_premultiplied_csc_constants(frame: &AVFrame) -> ([f32; 9], [f32; 3]) {
    let full_range = is_frame_full_range(frame);
    let bits = get_frame_bits_per_channel(frame);
    let channel_range = (1 << bits) as f64;
    let y_min = if full_range { 0.0 } else { (16 << (bits - 8)) as f64 };
    let y_max = if full_range { channel_range - 1.0 } else { (235 << (bits - 8)) as f64 };
    let y_scale = (channel_range - 1.0) / (y_max - y_min);
    let uv_min = if full_range { 0.0 } else { (16 << (bits - 8)) as f64 };
    let uv_max = if full_range { channel_range - 1.0 } else { (240 << (bits - 8)) as f64 };
    let uv_scale = (channel_range - 1.0) / (uv_max - uv_min);

    let offsets = [
        (y_min / (channel_range - 1.0)) as f32,
        (channel_range / 2.0 / (channel_range - 1.0)) as f32,
        (channel_range / 2.0 / (channel_range - 1.0)) as f32,
    ];

    // Start with the standard full range color matrix
    let mut matrix = match get_frame_colorspace(frame, COLORSPACE_REC_601) {
        COLORSPACE_REC_709 => [1.0, 1.0, 1.0, 0.0, -0.1873, 1.8556, 1.5748, -0.4681, 0.0],
        COLORSPACE_REC_2020 => [1.0, 1.0, 1.0, 0.0, -0.1646, 1.8814, 1.4746, -0.5714, 0.0],
        _ => [1.0, 1.0, 1.0, 0.0, -0.3441, 1.7720, 1.4020, -0.7141, 0.0],
    };

    // Scale the color matrix according to the color range
    for (i, value) in matrix.iter_mut().enumerate() {
        *value = (*value as f64 * if i < 3 { y_scale } else { uv_scale }) as f32;
    }
    (matrix, offsets)
}

pub fn get_frame_chroma_cositing_offsets(frame: &AVFrame) -> [f32; 2] {
    let Some(desc) = (unsafe { av_pix_fmt_desc_get(get_frame_sw_pixel_format(frame)).as_ref() }) else {
        return [0.0, 0.0];
    };
    let [x, y] = match frame.chroma_location {
        AVChromaLocation::AVCHROMA_LOC_CENTER => [0.0, 0.0],
        AVChromaLocation::AVCHROMA_LOC_TOPLEFT => [0.5, 0.5],
        AVChromaLocation::AVCHROMA_LOC_TOP => [0.0, 0.5],
        AVChromaLocation::AVCHROMA_LOC_BOTTOMLEFT => [0.5, -0.5],
        AVChromaLocation::AVCHROMA_LOC_BOTTOM => [0.0, -0.5],
        _ => [0.5, 0.0],
    };
    // Force the offsets to 0 if chroma is not subsampled in that dimension
    [if desc.log2_chroma_w == 0 { 0.0 } else { x }, if desc.log2_chroma_h == 0 { 0.0 } else { y }]
}
