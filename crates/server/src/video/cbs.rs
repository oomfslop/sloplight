//! Writes the colors to the headers of encoders that don't

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr;

use log::error;

use super::client::Replacement;
use super::ffmpeg::{self, describe_error, sys};

struct Context(*mut sys::CodedBitstreamContext);

impl Context {
    fn new(codec: sys::AVCodecID) -> Option<Self> {
        let mut context = ptr::null_mut();
        let result = unsafe { sys::ff_cbs_init(&mut context, codec, ptr::null_mut()) };
        (result == 0).then_some(Self(context))
    }

    fn read(&self, packet: &ffmpeg::Packet) -> Option<Fragment> {
        let mut fragment = Fragment::new();
        let result = unsafe { sys::ff_cbs_read_packet(self.0, &mut fragment.0, packet.as_ptr()) };
        if result < 0 {
            error!("Couldn't read packet: {}", describe_error(result));
            return None;
        }
        Some(fragment)
    }

    /// # Safety
    /// The unit is the content of one of this type.
    unsafe fn write<T>(&self, kind: u8, unit: &mut T) -> Option<Vec<u8>> {
        let mut fragment = Fragment::new();
        let unit = ptr::from_mut(unit).cast::<c_void>();
        let result = unsafe {
            sys::ff_cbs_insert_unit_content(&mut fragment.0, -1, kind.into(), unit, ptr::null_mut())
        };
        if result < 0 {
            error!("Could not insert NAL unit SPS: {}", describe_error(result));
            return None;
        }
        let result = unsafe { sys::ff_cbs_write_fragment_data(self.0, &mut fragment.0) };
        if result < 0 {
            error!("Could not write fragment data: {}", describe_error(result));
            return None;
        }
        let data = unsafe { std::slice::from_raw_parts(fragment.0.data, fragment.0.data_size) };
        Some(data.to_vec())
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe { sys::ff_cbs_close(&mut self.0) };
    }
}

struct Fragment(sys::CodedBitstreamFragment);

impl Fragment {
    fn new() -> Self {
        Self(unsafe { MaybeUninit::zeroed().assume_init() })
    }
}

impl Drop for Fragment {
    fn drop(&mut self) {
        unsafe { sys::ff_cbs_fragment_free(&mut self.0) };
    }
}

/// Not through the stack: the VPS of HEVC has 8 MB
///
/// # Safety
/// The type is plain data, or the copy isn't used after the original is freed.
unsafe fn copy<T>(value: &T) -> Box<T> {
    let mut copy = Box::new_uninit();
    unsafe {
        ptr::copy_nonoverlapping(value, copy.as_mut_ptr(), 1);
        copy.assume_init()
    }
}

pub fn replace_h264_headers(
    encoder: &sys::AVCodecContext,
    packet: &ffmpeg::Packet,
) -> Option<Vec<Replacement>> {
    let context = Context::new(sys::AV_CODEC_ID_H264)?;
    let _fragment = context.read(packet)?;
    unsafe {
        let h264 = (*context.0)
            .priv_data
            .cast::<sys::CodedBitstreamH264Context>();
        let old = (*h264).active_sps.as_ref()?;
        let mut old = copy(old);
        let mut sps = copy(&*old);
        if encoder.refs > 0 {
            sps.max_num_ref_frames = encoder.refs as u8;
        }
        sps.vui_parameters_present_flag = 1;
        let mut vui: sys::H264RawVUI = MaybeUninit::zeroed().assume_init();
        vui.video_format = 5;
        vui.colour_description_present_flag = 1;
        vui.video_signal_type_present_flag = 1;
        vui.video_full_range_flag = u8::from(encoder.color_range == sys::AVCOL_RANGE_JPEG);
        vui.colour_primaries = encoder.color_primaries as u8;
        vui.transfer_characteristics = encoder.color_trc as u8;
        vui.matrix_coefficients = encoder.colorspace as u8;
        vui.low_delay_hrd_flag = 1;
        vui.bitstream_restriction_flag = 1;
        vui.motion_vectors_over_pic_boundaries_flag = 1;
        vui.log2_max_mv_length_horizontal = 16;
        vui.log2_max_mv_length_vertical = 16;
        vui.max_num_reorder_frames = 0;
        vui.max_dec_frame_buffering = sps.max_num_ref_frames;
        sps.vui = vui;

        let kind = sps.nal_unit_header.nal_unit_type;
        Some(vec![Replacement {
            new: Context::new(sys::AV_CODEC_ID_H264)?.write(kind, &mut *sps)?,
            old: context.write(kind, &mut *old)?,
        }])
    }
}

pub fn replace_hevc_headers(
    encoder: &sys::AVCodecContext,
    packet: &ffmpeg::Packet,
) -> Option<Vec<Replacement>> {
    let context = Context::new(sys::AV_CODEC_ID_HEVC)?;
    let _fragment = context.read(packet)?;
    unsafe {
        let hevc = (*context.0)
            .priv_data
            .cast::<sys::CodedBitstreamH265Context>();
        let mut old_vps = copy((*hevc).active_vps.as_ref()?);
        let mut old_sps = copy((*hevc).active_sps.as_ref()?);
        let mut vps = copy(&*old_vps);
        let mut sps = copy(&*old_sps);
        vps.profile_tier_level.general_profile_compatibility_flag[4] = 1;
        sps.profile_tier_level.general_profile_compatibility_flag[4] = 1;

        sps.vui_parameters_present_flag = 1;
        let mut vui: sys::H265RawVUI = MaybeUninit::zeroed().assume_init();
        vui.video_format = 5;
        vui.colour_description_present_flag = 1;
        vui.video_signal_type_present_flag = 1;
        vui.video_full_range_flag = u8::from(encoder.color_range == sys::AVCOL_RANGE_JPEG);
        vui.colour_primaries = encoder.color_primaries as u8;
        vui.transfer_characteristics = encoder.color_trc as u8;
        vui.matrix_coefficients = encoder.colorspace as u8;
        vui.vui_timing_info_present_flag = vps.vps_timing_info_present_flag;
        vui.vui_num_units_in_tick = vps.vps_num_units_in_tick;
        vui.vui_time_scale = vps.vps_time_scale;
        vui.vui_poc_proportional_to_timing_flag = vps.vps_poc_proportional_to_timing_flag;
        vui.vui_num_ticks_poc_diff_one_minus1 = vps.vps_num_ticks_poc_diff_one_minus1;
        vui.bitstream_restriction_flag = 1;
        vui.motion_vectors_over_pic_boundaries_flag = 1;
        vui.restricted_ref_pic_lists_flag = 1;
        vui.log2_max_mv_length_horizontal = 15;
        vui.log2_max_mv_length_vertical = 15;
        sps.vui = vui;

        let writer = Context::new(sys::AV_CODEC_ID_HEVC)?;
        let vps_kind = vps.nal_unit_header.nal_unit_type;
        let sps_kind = sps.nal_unit_header.nal_unit_type;
        Some(vec![
            Replacement {
                new: writer.write(vps_kind, &mut *vps)?,
                old: context.write(vps_kind, &mut *old_vps)?,
            },
            Replacement {
                new: writer.write(sps_kind, &mut *sps)?,
                old: context.write(sps_kind, &mut *old_sps)?,
            },
        ])
    }
}

/// Whether the packet's headers have the colors
pub fn has_vui(packet: &ffmpeg::Packet, codec: sys::AVCodecID) -> bool {
    let Some(context) = Context::new(codec) else {
        return false;
    };
    let Some(_fragment) = context.read(packet) else {
        return false;
    };
    unsafe {
        let private = (*context.0).priv_data;
        let has_vui = if codec == sys::AV_CODEC_ID_H264 {
            (*private.cast::<sys::CodedBitstreamH264Context>())
                .active_sps
                .as_ref()
                .map(|sps| sps.vui_parameters_present_flag)
        } else {
            (*private.cast::<sys::CodedBitstreamH265Context>())
                .active_sps
                .as_ref()
                .map(|sps| sps.vui_parameters_present_flag)
        };
        has_vui == Some(1)
    }
}
