//! The encoder's settings: resolved for a stream, set before Init and checked after it

use std::ffi::c_int;
use std::fmt::Display;

use log::{debug, error, info, warn};
use windows::core::{PCWSTR, w};

use super::Failure;
use super::sdk::{self, Component, Interface, Property, Rate};
use crate::settings::OptionalInt;
use crate::video::backend::{EncodeParams, PixelFormat, Rational};
use crate::win_capture::get_exact_frame_rate;

const MAX_LTR_SLOTS: usize = 4;
pub const MAX_INPUT_QUEUE_SIZE: usize = 32;

const CONSTANT_QP: i64 = 0;
/// Same value for every codec, unlike the latency constrained mode
const PEAK_CONSTRAINED_VBR: i64 = 2;
const QVBR: i64 = 4;
const AV1_CONTINUOUS_REFRESH: i64 = 2;
const PA_LOOKAHEAD_DEPTH: PCWSTR = w!("PALookAheadBufferDepth");
const AV1_LATENCY_MODE: PCWSTR = w!("Av1EncodingLatencyMode");
const AV1_TILES: PCWSTR = w!("Av1NumTilesPerFrame");

/// The amd_* settings for the stream's codec, -1 if unset
pub struct Settings {
    usage: c_int,
    quality_preset: c_int,
    rate_control: c_int,
    preanalysis: c_int,
    vbaq: c_int,
    coder: c_int,
    enforce_hrd: c_int,
    qvbr_quality_level: c_int,
    ltr_frames: c_int,
    input_queue_size: c_int,
    smart_access_video: c_int,
    low_latency_mode: c_int,
    high_motion_quality_boost: c_int,
    av1_screen_content: c_int,
    av1_latency_mode: c_int,
    av1_tiles: c_int,
}

impl Settings {
    pub fn get(video_format: c_int) -> Self {
        let amd = crate::settings::get().video.amd;
        let select = |h264: OptionalInt, hevc: OptionalInt, av1: OptionalInt| {
            match video_format {
                0 => h264,
                1 => hevc,
                _ => av1,
            }
            .unwrap_or(-1)
        };
        Settings {
            usage: select(amd.amd_usage_h264, amd.amd_usage_hevc, amd.amd_usage_av1),
            quality_preset: select(
                amd.amd_quality_h264,
                amd.amd_quality_hevc,
                amd.amd_quality_av1,
            ),
            rate_control: select(amd.amd_rc_h264, amd.amd_rc_hevc, amd.amd_rc_av1),
            preanalysis: amd.amd_preanalysis.unwrap_or(-1),
            vbaq: amd.amd_vbaq.unwrap_or(-1),
            coder: amd.amd_coder,
            enforce_hrd: amd.amd_enforce_hrd.unwrap_or(-1),
            qvbr_quality_level: amd.amd_qvbr_quality_level.unwrap_or(-1),
            ltr_frames: amd.amd_ltr_frames,
            input_queue_size: amd.amd_input_queue_size,
            smart_access_video: amd.amd_smart_access_video.unwrap_or(-1),
            low_latency_mode: amd.amd_lowlatency_mode.unwrap_or(-1),
            high_motion_quality_boost: amd.amd_high_motion_quality_boost.unwrap_or(-1),
            av1_screen_content: amd.amd_av1_screen_content.unwrap_or(-1),
            av1_latency_mode: amd.amd_av1_latency_mode.unwrap_or(-1),
            av1_tiles: amd.amd_av1_tiles,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Stream {
    pub width: c_int,
    pub height: c_int,
    pub framerate: c_int,
    framerate_num: c_int,
    framerate_den: c_int,
    pub bitrate_kbps: c_int,
    pub slices_per_frame: c_int,
    reference_frames: c_int,
    pub video_format: c_int,
    /// 601, 709, 2020 SDR, 2020 PQ
    colorspace: c_int,
    full_range: bool,
    ten_bit: bool,
    pub p010: bool,
    intra_refresh: bool,
    vrr_low_latency: bool,
}

impl Stream {
    pub fn new(params: &EncodeParams) -> Self {
        let config = params.config;
        let framerate = get_exact_frame_rate(config).unwrap_or(Rational {
            numerator: if config.framerate > 0 {
                config.framerate
            } else {
                60
            },
            denominator: 1,
        });
        Self {
            width: config.width,
            height: config.height,
            framerate: config.framerate,
            framerate_num: framerate.numerator,
            framerate_den: framerate.denominator,
            bitrate_kbps: config.bitrate_kbps,
            slices_per_frame: config.slices_per_frame,
            reference_frames: config.reference_frames,
            video_format: config.format as c_int,
            colorspace: params.color.colorspace as c_int,
            full_range: params.color.is_full_range,
            ten_bit: params.color.bit_depth == 10,
            p010: params.pixels == PixelFormat::P010,
            intra_refresh: config.has_intra_refresh,
            vrr_low_latency: config.is_vrr_low_latency,
        }
    }

    /// About a frame of bits, as FFmpeg's amfenc. AMF's default of about a second lets an IDR or a
    /// scene change outgrow the stream's FEC blocks; losing it asks for another IDR as large.
    fn get_vbv_buffer_size(&self, bitrate: i64) -> i64 {
        bitrate * i64::from(self.framerate_den) / i64::from(self.framerate_num.max(1))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    H264,
    Hevc,
    Av1,
}

pub struct Codec {
    pub format: Format,
    pub name: &'static str,
    pub component: PCWSTR,
    usage: PCWSTR,
    quality_preset: PCWSTR,
    reference_frames: PCWSTR,
    target_bitrate: PCWSTR,
    peak_bitrate: PCWSTR,
    vbv_buffer_size: PCWSTR,
    max_frame_size: PCWSTR,
    framerate: PCWSTR,
    enforce_hrd: PCWSTR,
    rate_control: PCWSTR,
    skip_frame: PCWSTR,
    qvbr_quality_level: PCWSTR,
    preanalysis: PCWSTR,
    preanalysis_cap: PCWSTR,
    input_queue_size: PCWSTR,
    query_timeout: PCWSTR,
    smart_access_video: PCWSTR,
    smart_access_video_cap: PCWSTR,
    high_motion_quality_boost: PCWSTR,
    max_ltr_frames: PCWSTR,
    ltr_mode: PCWSTR,
    pub mark_ltr: PCWSTR,
    pub force_ltr_reference: PCWSTR,
    color_bit_depth: PCWSTR,
    color_profile: PCWSTR,
    transfer: PCWSTR,
    primaries: PCWSTR,
    pub hdr_metadata: PCWSTR,
    pub output_type: PCWSTR,
}

const H264: Codec = Codec {
    format: Format::H264,
    name: "H.264",
    component: w!("AMFVideoEncoderVCE_AVC"),
    usage: w!("Usage"),
    quality_preset: w!("QualityPreset"),
    reference_frames: w!("MaxNumRefFrames"),
    target_bitrate: w!("TargetBitrate"),
    peak_bitrate: w!("PeakBitrate"),
    vbv_buffer_size: w!("VBVBufferSize"),
    max_frame_size: w!("MaxAUSize"),
    framerate: w!("FrameRate"),
    enforce_hrd: w!("EnforceHRD"),
    rate_control: w!("RateControlMethod"),
    skip_frame: w!("RateControlSkipFrameEnable"),
    qvbr_quality_level: w!("QvbrQualityLevel"),
    preanalysis: w!("EnablePreAnalysis"),
    preanalysis_cap: w!("PreAnalysis"),
    input_queue_size: w!("InputQueueSize"),
    query_timeout: w!("QueryTimeout"),
    smart_access_video: w!("EnableEncoderSmartAccessVideo"),
    smart_access_video_cap: w!("EncoderSupportSmartAccessVideo"),
    high_motion_quality_boost: w!("HighMotionQualityBoostEnable"),
    max_ltr_frames: w!("MaxOfLTRFrames"),
    ltr_mode: w!("LTRMode"),
    mark_ltr: w!("MarkCurrentWithLTRIndex"),
    force_ltr_reference: w!("ForceLTRReferenceBitfield"),
    color_bit_depth: w!("ColorBitDepth"),
    color_profile: w!("OutColorProfile"),
    transfer: w!("OutColorTransferChar"),
    primaries: w!("OutColorPrimaries"),
    hdr_metadata: w!("InHDRMetadata"),
    output_type: w!("OutputDataType"),
};

const HEVC: Codec = Codec {
    format: Format::Hevc,
    name: "HEVC",
    component: w!("AMFVideoEncoderHW_HEVC"),
    usage: w!("HevcUsage"),
    quality_preset: w!("HevcQualityPreset"),
    reference_frames: w!("HevcMaxNumRefFrames"),
    target_bitrate: w!("HevcTargetBitrate"),
    peak_bitrate: w!("HevcPeakBitrate"),
    vbv_buffer_size: w!("HevcVBVBufferSize"),
    max_frame_size: w!("HevcMaxAUSize"),
    framerate: w!("HevcFrameRate"),
    enforce_hrd: w!("HevcEnforceHRD"),
    rate_control: w!("HevcRateControlMethod"),
    skip_frame: w!("HevcRateControlSkipFrameEnable"),
    qvbr_quality_level: w!("HevcQvbrQualityLevel"),
    preanalysis: w!("HevcEnablePreAnalysis"),
    preanalysis_cap: w!("HevcPreAnalysis"),
    input_queue_size: w!("HevcInputQueueSize"),
    query_timeout: w!("HevcQueryTimeout"),
    smart_access_video: w!("HevcEnableEncoderSmartAccessVideo"),
    smart_access_video_cap: w!("HevcEncoderSupportSmartAccessVideo"),
    high_motion_quality_boost: w!("HevcHighMotionQualityBoostEnable"),
    max_ltr_frames: w!("HevcMaxOfLTRFrames"),
    ltr_mode: w!("HevcLTRMode"),
    mark_ltr: w!("HevcMarkCurrentWithLTRIndex"),
    force_ltr_reference: w!("HevcForceLTRReferenceBitfield"),
    color_bit_depth: w!("HevcColorBitDepth"),
    color_profile: w!("HevcOutColorProfile"),
    transfer: w!("HevcOutColorTransferChar"),
    primaries: w!("HevcOutColorPrimaries"),
    hdr_metadata: w!("HevcInHDRMetadata"),
    output_type: w!("HevcOutputDataType"),
};

const AV1: Codec = Codec {
    format: Format::Av1,
    name: "AV1",
    component: w!("AMFVideoEncoderHW_AV1"),
    usage: w!("Av1Usage"),
    quality_preset: w!("Av1QualityPreset"),
    reference_frames: w!("Av1MaxNumRefFrames"),
    target_bitrate: w!("Av1TargetBitrate"),
    peak_bitrate: w!("Av1PeakBitrate"),
    vbv_buffer_size: w!("Av1VBVBufferSize"),
    max_frame_size: w!("Av1MaxCompressedFrameSize"),
    framerate: w!("Av1FrameRate"),
    enforce_hrd: w!("Av1EnforceHRD"),
    rate_control: w!("Av1RateControlMethod"),
    skip_frame: w!("Av1RateControlSkipFrameEnable"),
    qvbr_quality_level: w!("Av1QvbrQualityLevel"),
    preanalysis: w!("Av1EnablePreAnalysis"),
    preanalysis_cap: w!("Av1PreAnalysis"),
    input_queue_size: w!("Av1InputQueueSize"),
    query_timeout: w!("Av1QueryTimeout"),
    smart_access_video: w!("Av1EnableEncoderSmartAccessVideo"),
    smart_access_video_cap: w!("Av1EncoderSupportSmartAccessVideo"),
    high_motion_quality_boost: w!("Av1HighMotionQualityBoost"),
    max_ltr_frames: w!("Av1MaxNumLTRFrames"),
    ltr_mode: w!("Av1LTRMode"),
    mark_ltr: w!("Av1MarkCurrentWithLTRIndex"),
    force_ltr_reference: w!("Av1ForceLTRReferenceBitfield"),
    color_bit_depth: w!("Av1ColorBitDepth"),
    color_profile: w!("Av1OutputColorProfile"),
    transfer: w!("Av1OutputColorTransferChar"),
    primaries: w!("Av1OutputColorPrimaries"),
    hdr_metadata: w!("Av1InHDRMetadata"),
    output_type: w!("Av1OutputFrameType"),
};

pub struct Plan {
    pub stream: Stream,
    pub codec: Codec,
    usage: Option<i64>,
    quality_preset: Option<i64>,
    rate_control: Option<i64>,
    pub preanalysis: bool,
    adaptive_quantization: Option<bool>,
    cabac: Option<bool>,
    enforce_hrd: Option<bool>,
    qvbr_quality_level: Option<i64>,
    reference_frames: Option<i64>,
    ltr_frames: usize,
    input_queue_size: Option<i64>,
    smart_access_video: Option<bool>,
    low_latency_mode: Option<bool>,
    high_motion_quality_boost: Option<bool>,
    av1_screen_content: Option<bool>,
    av1_latency_mode: Option<i64>,
    av1_tiles: Option<i64>,
    av1_tiles_override: c_int,
    /// Blocks per frame, for AV1 the frames of a cycle
    intra_refresh: Option<i64>,
}

fn requires_preanalysis(rate_control: Option<i64>) -> bool {
    // QVBR, HQVBR, HQCBR
    rate_control.is_some_and(|mode| (QVBR..=6).contains(&mode))
}

impl Plan {
    pub fn resolve(stream: Stream, settings: &Settings, active_encoders: i32) -> Self {
        let set = |value: c_int| (value >= 0).then_some(i64::from(value));
        let set_bool = |value: c_int| (value >= 0).then_some(value != 0);

        let codec = match stream.video_format {
            0 => H264,
            1 => HEVC,
            _ => AV1,
        };

        let mut rate_control = set(settings.rate_control);
        let mut preanalysis = settings.preanalysis > 0;
        if requires_preanalysis(rate_control) && !preanalysis {
            info!("AMF: enabling native PreAnalysis required by the selected rate-control mode");
            preanalysis = true;
        }
        // PreAnalysis only takes NV12, and the modes that need it don't initialize without it
        if stream.ten_bit && preanalysis {
            info!(
                "AMF: disabling PreAnalysis for a 10-bit encode session because the PreAnalysis component only consumes NV12"
            );
            preanalysis = false;
            if let Some(mode) = rate_control.filter(|_| requires_preanalysis(rate_control)) {
                warn!(
                    "AMF: rate-control mode {mode} requires PreAnalysis, which cannot run on a 10-bit (P010) pipeline; demoting to PEAK_CONSTRAINED_VBR ({PEAK_CONSTRAINED_VBR}) so the HDR session can initialize"
                );
                rate_control = Some(PEAK_CONSTRAINED_VBR);
            }
        }
        // AMD documents VBAQ and CAQ as incompatible with CQP
        let mut adaptive_quantization = set_bool(settings.vbaq);
        if rate_control == Some(CONSTANT_QP) {
            if adaptive_quantization == Some(true) {
                info!("AMF: disabling adaptive quantization because CQP rate control is selected");
            }
            adaptive_quantization = Some(false);
        }

        let mut ltr_frames = settings.ltr_frames.max(0) as usize;
        let input_queue_size = if settings.input_queue_size > 0 {
            if stream.vrr_low_latency && settings.input_queue_size > 1 {
                info!(
                    "AMF: explicit input queue size {} overrides the VRR low-latency queue request",
                    settings.input_queue_size
                );
            }
            set(settings.input_queue_size)
        } else if stream.vrr_low_latency {
            info!("AMF: using input queue size 1 for VRR low-latency mode");
            Some(1)
        } else {
            None
        };

        let mut intra_refresh = None;
        let mut reference_frames = set(stream.reference_frames).filter(|&frames| frames > 0);
        if stream.intra_refresh && stream.width > 0 && stream.height > 0 {
            const PERIOD_FRAMES: i64 = 300;
            intra_refresh = Some(match codec.format {
                Format::Av1 => PERIOD_FRAMES,
                format => {
                    let edge = if format == Format::H264 { 16 } else { 64 };
                    let blocks = i64::from((stream.width as u32).div_ceil(edge))
                        * i64::from((stream.height as u32).div_ceil(edge));
                    let frames = blocks.min(PERIOD_FRAMES - 1);
                    (blocks + frames - 1) / frames
                }
            });
            // AMD: "With user control of LTR, Intra-refresh features are not supported"
            if ltr_frames > 0 {
                warn!(
                    "AMF: disabling LTR because the client requested intra refresh, which AMF does not support alongside user-controlled LTR"
                );
                ltr_frames = 0;
            }
            let is_av1 = codec.format == Format::Av1;
            info!(
                "AMF: enabling client-requested intra refresh (period={PERIOD_FRAMES}, blocks_per_slot={}, AV1_mode={}, AV1_cycle={})",
                intra_refresh.filter(|_| !is_av1).unwrap_or(0),
                if is_av1 { AV1_CONTINUOUS_REFRESH } else { 0 },
                intra_refresh.filter(|_| is_av1).unwrap_or(0),
            );
            // AMF has H.264 intra refresh only with more than one reference frame
            if codec.format == Format::H264 && reference_frames.unwrap_or(0) < 2 {
                match reference_frames {
                    None => info!(
                        "AMF: applying the intra-refresh minimum of 2 reference frames (client sent no reference-frame limit)"
                    ),
                    Some(frames) => info!(
                        "AMF: raised the client reference-frame limit from {frames} to 2 because H.264 intra refresh requires more than one reference frame"
                    ),
                }
                reference_frames = Some(2);
            }
        }

        // Radeon drivers can wedge VCN when a second high-rate session enables either of these.
        // The ultra low latency usage stays active without them.
        let mut low_latency_mode = set_bool(settings.low_latency_mode);
        let mut high_motion_quality_boost = set_bool(settings.high_motion_quality_boost);
        if active_encoders > 1
            && (low_latency_mode == Some(true) || high_motion_quality_boost == Some(true))
        {
            low_latency_mode = low_latency_mode.filter(|&enabled| !enabled);
            high_motion_quality_boost = high_motion_quality_boost.filter(|&enabled| !enabled);
            warn!(
                "AMF: preserving concurrent native session by leaving the optional Low Latency Mode/high-motion overrides unset; the AMF ultra-low-latency usage preset remains active"
            );
        }
        // Both together have wedged AMF and reset the GPU in an HEVC 4K120 HDR stream
        let mut smart_access_video = set_bool(settings.smart_access_video);
        if smart_access_video == Some(true) && low_latency_mode == Some(true) {
            warn!(
                "AMF: disabling Smart Access Video because AMF Low Latency Mode is enabled; this combination has caused AMD GPU watchdog resets"
            );
            smart_access_video = Some(false);
        }

        Self {
            usage: set(settings.usage),
            quality_preset: set(settings.quality_preset),
            rate_control,
            preanalysis,
            adaptive_quantization,
            cabac: match settings.coder {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
            enforce_hrd: set_bool(settings.enforce_hrd),
            qvbr_quality_level: set(settings.qvbr_quality_level),
            reference_frames,
            ltr_frames,
            input_queue_size,
            smart_access_video,
            low_latency_mode,
            high_motion_quality_boost,
            av1_screen_content: set_bool(settings.av1_screen_content),
            av1_latency_mode: set(settings.av1_latency_mode),
            av1_tiles: match settings.av1_tiles {
                1 | 2 | 4 => set(settings.av1_tiles),
                _ => set(stream.slices_per_frame).filter(|&slices| slices > 1),
            },
            av1_tiles_override: settings.av1_tiles,
            intra_refresh,
            stream,
            codec,
        }
    }
}

pub struct Applied {
    rate_control: Option<i64>,
    caps_frame_size: bool,
    disables_skip_frame: bool,
    pub ltr_slots: usize,
}

fn apply<T: Property>(
    component: &Component,
    name: PCWSTR,
    requested: T,
    label: impl Display,
) -> Result<(), Failure> {
    let set = component.set(name, requested);
    let (get, applied) = component.get(name, T::default());
    if set != sdk::OK || get != sdk::OK || applied != requested {
        warn!(
            "AMF: failed to apply {label} (requested={requested}, applied={applied}, set={set}, get={get})"
        );
        return Err(Failure::UnsupportedFormat);
    }
    Ok(())
}

/// Whether the runtime has the property. Old VCE runtimes reject the ones they don't know with
/// INVALID_ARG, both when set and read.
fn apply_optional<T: Property>(
    component: &Component,
    name: PCWSTR,
    requested: T,
    label: impl Display,
    allow_invalid_arg: bool,
) -> Result<bool, Failure> {
    let set = component.set(name, requested);
    let (get, applied) = component.get(name, T::default());
    if matches!(
        set,
        sdk::ACCESS_DENIED | sdk::NOT_IMPLEMENTED | sdk::NOT_SUPPORTED | sdk::NOT_FOUND
    ) || (allow_invalid_arg && set == sdk::INVALID_ARG && get == sdk::INVALID_ARG)
    {
        info!(
            "AMF: {label} is unavailable on this runtime (set={set}, get={get}); continuing with the driver default"
        );
        return Ok(false);
    }
    if set != sdk::OK || get != sdk::OK || applied != requested {
        warn!(
            "AMF: failed to apply {label} (requested={requested}, applied={applied}, set={set}, get={get})"
        );
        return Err(Failure::UnsupportedFormat);
    }
    Ok(true)
}

fn configure_ltr(component: &Component, caps: Option<&Interface>, plan: &Plan) -> usize {
    let codec = &plan.codec;
    if plan.ltr_frames == 0 {
        return 0;
    }
    let mut supported = plan.ltr_frames.min(MAX_LTR_SLOTS) as i64;
    if let Some(max) = component
        .get_max(codec.max_ltr_frames)
        .filter(|&max| max > 0)
    {
        supported = supported.min(max);
    }
    if let Some(caps) = caps.filter(|_| codec.format == Format::Av1) {
        let (result, max) = caps.get(w!("Av1CapMaxNumLTRFrames"), 0_i64);
        if result == sdk::OK && max >= 0 {
            supported = supported.min(max);
        }
    }
    if supported == 0 {
        warn!("AMF: LTR requested, but the driver reports no available LTR slots; disabling RFI");
        return 0;
    }

    const RESET_UNUSED: i64 = 0;
    let max_result = component.set(codec.max_ltr_frames, supported);
    let mode_result = component.set(codec.ltr_mode, RESET_UNUSED);
    let (get_result, applied) = component.get(codec.max_ltr_frames, 0_i64);
    if max_result != sdk::OK || mode_result != sdk::OK || get_result != sdk::OK || applied <= 0 {
        warn!(
            "AMF: failed to configure LTR reliably (max={max_result}, mode={mode_result}, readback={get_result}); disabling RFI"
        );
        component.set(codec.max_ltr_frames, 0_i64);
        return 0;
    }
    let slots = supported.min(applied) as usize;
    if slots != plan.ltr_frames {
        info!(
            "AMF: clamped requested LTR slots from {} to driver-supported value {slots}",
            plan.ltr_frames
        );
    }
    slots
}

fn configure_smart_access_video(
    component: &Component,
    caps: Option<&Interface>,
    plan: &Plan,
) -> Result<(), Failure> {
    let Some(enable) = plan.smart_access_video else {
        return Ok(());
    };
    let supported = caps
        .map(|caps| caps.get(plan.codec.smart_access_video_cap, false))
        .and_then(|(result, supported)| (result == sdk::OK).then_some(supported));
    if supported == Some(true) {
        return apply(
            component,
            plan.codec.smart_access_video,
            enable,
            "Smart Access Video",
        );
    }
    if enable {
        warn!(
            "AMF: Smart Access Video was requested, but AMFCaps does not report support (SAV={})",
            if supported.is_some() { "no" } else { "unknown" }
        );
        return Err(Failure::UnsupportedFormat);
    }
    Ok(())
}

fn configure_color(component: &Component, plan: &Plan) {
    let Stream {
        full_range,
        ten_bit,
        colorspace,
        ..
    } = plan.stream;
    match plan.codec.format {
        Format::H264 => component.set(w!("FullRangeColor"), full_range),
        Format::Hevc => component.set(w!("HevcNominalRange"), i64::from(full_range)),
        Format::Av1 => component.set(w!("Av1NominalRange"), full_range),
    };
    // Only the output: the input's color properties may enable AMF's own converter
    let (primaries, transfer, profile, full_profile) = match colorspace {
        0 => (6, 6, 0, 3),
        2 => (9, 14, 2, 8),
        3 => (9, 16, 2, 8),
        _ => (1, 1, 1, 7),
    };
    let codec = &plan.codec;
    component.set(codec.color_bit_depth, if ten_bit { 10_i64 } else { 8 });
    component.set(
        codec.color_profile,
        if full_range { full_profile } else { profile },
    );
    component.set(codec.transfer, transfer);
    component.set(codec.primaries, primaries);
}

pub fn configure(component: &Component, plan: &Plan) -> Result<Applied, Failure> {
    let Plan { stream, codec, .. } = plan;
    let format = codec.format;
    let name = codec.name;
    let bitrate = i64::from(stream.bitrate_kbps) * 1000;
    let vbv_buffer_size = stream.get_vbv_buffer_size(bitrate);

    let caps = component
        .get_caps()
        .inspect_err(|e| warn!("AMF: failed to query encoder capabilities, error: {e}"))
        .ok();
    let caps = caps.as_ref();
    if plan.preanalysis
        && caps.is_some_and(|caps| caps.get(codec.preanalysis_cap, true) == (sdk::OK, false))
    {
        warn!(
            "AMF: PreAnalysis is required by the requested configuration but unsupported by this encoder"
        );
        return Err(Failure::UnsupportedFormat);
    }

    if let Some(usage) = plan.usage {
        apply(
            component,
            codec.usage,
            usage,
            format_args!("{name} usage preset"),
        )?;
    }
    if let Some(preset) = plan.quality_preset {
        apply(
            component,
            codec.quality_preset,
            preset,
            format_args!("{name} quality preset"),
        )?;
    }
    if format == Format::H264 {
        const HIGH: i64 = 100;
        apply(component, w!("Profile"), HIGH, "H.264 profile")?;
    }
    if let Some(frames) = plan.reference_frames {
        apply(
            component,
            codec.reference_frames,
            frames,
            "the client reference-frame limit",
        )?;
    }
    component.set(codec.target_bitrate, bitrate);
    if plan.rate_control.is_some() {
        component.set(codec.peak_bitrate, bitrate);
        component.set(codec.vbv_buffer_size, vbv_buffer_size);
    }
    component.set(
        codec.framerate,
        Rate {
            num: stream.framerate_num as u32,
            den: stream.framerate_den as u32,
        },
    );
    let mut caps_frame_size = false;
    if let Some(enforce) = plan.enforce_hrd {
        apply(
            component,
            codec.enforce_hrd,
            enforce,
            format_args!("{name} HRD enforcement"),
        )?;
        if enforce {
            caps_frame_size = apply_optional(
                component,
                codec.max_frame_size,
                vbv_buffer_size * 4,
                format_args!("{name} maximum frame size"),
                false,
            )?;
        }
    }

    // Keyframes only come from forced ones. NUM_GOPS_PER_IDR stays unset for HEVC: RDNA4 freezes
    // when it's 0.
    match format {
        Format::H264 => {
            component.set(w!("IDRPeriod"), 0_i64);
            component.set(w!("DeBlockingFilter"), true);
            if let Some(cabac) = plan.cabac {
                let coder = if cabac { 1_i64 } else { 2 };
                apply(component, w!("CABACEnable"), coder, "H.264 entropy coder")?;
            }
        }
        Format::Hevc => {
            component.set(w!("HevcGOPSize"), 0_i64);
        }
        Format::Av1 => {
            const NO_RESTRICTIONS: i64 = 3;
            component.set(w!("Av1AlignmentMode"), NO_RESTRICTIONS);
            component.set(w!("Av1GOPSize"), 0_i64);
        }
    }
    if format != Format::Av1 {
        let vbaq = if format == Format::H264 {
            w!("EnableVBAQ")
        } else {
            w!("HevcEnableVBAQ")
        };
        if let Some(enable) = plan.adaptive_quantization {
            apply(component, vbaq, enable, format_args!("{name} VBAQ"))?;
        }
        if format == Format::H264 {
            component.set(w!("BPicturesPattern"), 0_i64);
        }
        // Like the input queue size, only set on request: forcing it freezes RDNA4 drivers
        if let Some(enable) = plan.low_latency_mode {
            apply(
                component,
                w!("LowLatencyInternal"),
                enable,
                format_args!("{name} low-latency mode"),
            )?;
        }
    }
    if let Some(size) = plan.input_queue_size {
        apply(
            component,
            codec.input_queue_size,
            size,
            format_args!("{name} input queue size"),
        )?;
    }
    configure_smart_access_video(component, caps, plan)?;
    component.set(codec.query_timeout, 1_i64);

    let configure_boost = || match plan.high_motion_quality_boost {
        Some(enable) => apply_optional(
            component,
            codec.high_motion_quality_boost,
            enable,
            format_args!("{name} high-motion quality boost"),
            true,
        )
        .map(drop),
        None => Ok(()),
    };
    let ltr_slots;
    if format == Format::Av1 {
        if let Some(mode) = plan.av1_latency_mode {
            apply(
                component,
                AV1_LATENCY_MODE,
                mode,
                "AV1 encoding latency mode",
            )?;
        }
        if let Some(enable) = plan.av1_screen_content {
            apply(
                component,
                w!("Av1ScreenContentTools"),
                enable,
                "AV1 screen-content tools",
            )?;
        }
        configure_boost()?;
        if let Some(enable) = plan.adaptive_quantization {
            apply(
                component,
                w!("Av1AQMode"),
                i64::from(enable),
                "AV1 adaptive quantization",
            )?;
        }
        ltr_slots = configure_ltr(component, caps, plan);
        if let Some(cycle) = plan.intra_refresh {
            apply(
                component,
                w!("Av1IntraRefreshMode"),
                AV1_CONTINUOUS_REFRESH,
                "AV1 intra-refresh mode",
            )?;
            apply(
                component,
                w!("Av1IntraRefreshNumOfStripes"),
                cycle,
                "AV1 intra-refresh stripes",
            )?;
        }
        if let Some(tiles) = plan.av1_tiles {
            // The driver may round the count, it's read back after Init
            let result = component.set(AV1_TILES, tiles);
            if result != sdk::OK {
                warn!("AMF: failed to request AV1 tiles (requested={tiles}, result={result})");
                return Err(Failure::UnsupportedFormat);
            }
        }
    } else {
        let (refresh, slices) = if format == Format::H264 {
            (w!("IntraRefreshMBsNumberPerSlot"), w!("SlicesPerFrame"))
        } else {
            const MAIN: i64 = 1;
            const MAIN_10: i64 = 2;
            let profile = if stream.ten_bit { MAIN_10 } else { MAIN };
            component.set(w!("HevcProfile"), profile);
            (
                w!("HevcIntraRefreshCTBsNumberPerSlot"),
                w!("HevcSlicesPerFrame"),
            )
        };
        ltr_slots = configure_ltr(component, caps, plan);
        configure_boost()?;
        if let Some(blocks) = plan.intra_refresh {
            apply(
                component,
                refresh,
                blocks,
                format_args!("{name} intra-refresh blocks"),
            )?;
        }
        // Only a request: Moonlight for Nintendo Switch asks for four, a driver that refuses
        // still encodes a valid stream
        let requested = i64::from(stream.slices_per_frame);
        if requested > 1 {
            let set = component.set(slices, requested);
            let (get, applied) = component.get(slices, 0_i64);
            if set != sdk::OK || get != sdk::OK || applied != requested {
                warn!(
                    "AMF: the driver did not apply the client's {name} slices per frame (requested={requested}, driver={applied}, set={set}, get={get}); continuing with the driver's slice count"
                );
            }
        }
    }

    // AMD's sample sets the rate control before PreAnalysis, whose properties can fail otherwise
    let mut rate_control = plan.rate_control;
    if let Some(mode) = plan.rate_control
        && !apply_optional(
            component,
            codec.rate_control,
            mode,
            "rate-control mode",
            true,
        )?
    {
        if requires_preanalysis(rate_control) {
            warn!(
                "AMF: rate-control mode {mode} requires PreAnalysis and cannot fall back to the usage-preset default"
            );
            return Err(Failure::UnsupportedFormat);
        }
        warn!(
            "AMF: rate-control mode {mode} is unavailable; using the encoder usage-preset default"
        );
        rate_control = None;
    }
    if plan.preanalysis {
        apply(component, codec.preanalysis, true, "PreAnalysis")?;
        apply(
            component,
            PA_LOOKAHEAD_DEPTH,
            1_i64,
            "PreAnalysis lookahead depth",
        )?;
    }
    let disables_skip_frame = apply_optional(
        component,
        codec.skip_frame,
        false,
        "rate-control frame skipping",
        true,
    )?;
    if let Some(level) = plan
        .qvbr_quality_level
        .filter(|_| rate_control == Some(QVBR))
    {
        apply(
            component,
            codec.qvbr_quality_level,
            level,
            "QVBR quality level",
        )?;
    }

    configure_color(component, plan);

    if stream.intra_refresh && format == Format::Hevc && stream.width > 0 && stream.height > 0 {
        // Xbox needs a finite GOP
        const GOP_FRAMES: u32 = 120;
        let rows = (stream.height as u32).div_ceil(64).div_ceil(GOP_FRAMES);
        let blocks = i64::from(rows) * i64::from((stream.width as u32).div_ceil(64));
        apply(
            component,
            w!("HevcGOPSize"),
            i64::from(GOP_FRAMES),
            "HEVC GDR GOP size",
        )?;
        apply(
            component,
            w!("HevcIntraRefreshCTBsNumberPerSlot"),
            blocks,
            "HEVC GDR CTBs per slot",
        )?;
        info!("AMF: configured HEVC intra refresh with GOP={GOP_FRAMES}, CTBs per slot={blocks}");
    }

    // The usage resets it, so it comes last. It's a hint: neither the instance count nor reading
    // it back tells that frames are split.
    // https://github.com/GPUOpen-LibrariesAndSDKs/AMF/issues/585
    if let (Some(caps), Some((instances, hint))) = (caps, get_split_frame_names(format))
        && caps.get(instances, 0_i64).1 > 1
        && !component.get(hint, false).1
        && apply(component, hint, true, "split-frame hint").is_err()
    {
        info!("AMF: split-frame hint was not accepted; continuing with driver-selected scheduling");
    }

    Ok(Applied {
        rate_control,
        caps_frame_size,
        disables_skip_frame,
        ltr_slots,
    })
}

fn get_split_frame_names(format: Format) -> Option<(PCWSTR, PCWSTR)> {
    match format {
        Format::H264 => None,
        Format::Hevc => Some((w!("HevcNumOfHwInstances"), w!("HevcMultiHwInstanceEncode"))),
        Format::Av1 => Some((w!("Av1CapNumOfHwInstances"), w!("Av1MultiHwInstanceEncode"))),
    }
}

pub struct Verified {
    pub input_queue_size: usize,
    pub has_query_timeout: bool,
}

fn verify_kept<T: Property>(
    component: &Component,
    name: PCWSTR,
    requested: T,
    label: &str,
) -> Result<(), Failure> {
    let (result, applied) = component.get(name, T::default());
    if result != sdk::OK || applied != requested {
        error!(
            "AMF: driver changed the requested {label} after Init (requested={requested}, applied={applied}, result={result})"
        );
        return Err(Failure::UnsupportedFormat);
    }
    Ok(())
}

/// Some runtimes accept a property before Init and substitute another value in it
pub fn verify(component: &Component, plan: &Plan, applied: &Applied) -> Result<Verified, Failure> {
    let codec = &plan.codec;
    if let Some((_, hint)) = get_split_frame_names(codec.format) {
        let (result, enabled) = component.get(hint, false);
        info!(
            "AMF: split-frame hint after Init={}; active multi-engine encoding is not verified",
            match (result, enabled) {
                (sdk::OK, true) => "true",
                (sdk::OK, false) => "false",
                _ => "unavailable",
            }
        );
    }
    if codec.format == Format::Av1 {
        let (result, tiles) = component.get(AV1_TILES, 0_i64);
        if result == sdk::OK && tiles > 0 {
            info!(
                "AMF: AV1 tiles after Init (host_override={}, client_slices={}, requested={}, driver_reported={tiles}; requested=0 means preset default, not proof of multi-engine encoding)",
                plan.av1_tiles_override,
                plan.stream.slices_per_frame,
                plan.av1_tiles.unwrap_or(0)
            );
            if let Some(requested) = plan.av1_tiles.filter(|&requested| requested != tiles) {
                warn!(
                    "AMF: driver adjusted AV1 tile request from {requested} to {tiles}; this is not an exact tile-count comparison"
                );
            }
        } else {
            warn!("AMF: AV1 tile count unavailable after Init (result={result}, reported={tiles})");
            if plan.av1_tiles.is_some() {
                return Err(Failure::UnsupportedFormat);
            }
        }
    }

    if plan.preanalysis {
        verify_kept(component, codec.preanalysis, true, "PreAnalysis state")?;
        let (result, engine) = component.get(w!("PAEngineType"), 0_i64);
        if result == sdk::OK {
            debug!("AMF: driver-selected PreAnalysis engine={engine}");
        } else {
            debug!(
                "AMF: runtime does not expose the optional PreAnalysis engine (result={result})"
            );
        }
        verify_kept(component, PA_LOOKAHEAD_DEPTH, 1_i64, "PreAnalysis depth")?;
    }
    if let Some(mode) = applied.rate_control {
        verify_kept(component, codec.rate_control, mode, "rate-control mode")?;
    }
    if let Some(frames) = plan.reference_frames {
        verify_kept(
            component,
            codec.reference_frames,
            frames,
            "reference-frame limit",
        )?;
    }
    if applied.rate_control == Some(CONSTANT_QP) {
        const LABEL: &str = "adaptive quantization with CQP";
        match codec.format {
            Format::H264 => verify_kept(component, w!("EnableVBAQ"), false, LABEL)?,
            Format::Hevc => verify_kept(component, w!("HevcEnableVBAQ"), false, LABEL)?,
            Format::Av1 => verify_kept(component, w!("Av1AQMode"), 0_i64, LABEL)?,
        }
    }
    if applied.disables_skip_frame {
        verify_kept(
            component,
            codec.skip_frame,
            false,
            "rate-control frame-skipping state",
        )?;
    }
    if let Some(level) = plan
        .qvbr_quality_level
        .filter(|_| applied.rate_control == Some(QVBR))
    {
        verify_kept(component, codec.qvbr_quality_level, level, "QVBR quality")?;
    }
    if let Some(size) = plan.input_queue_size {
        verify_kept(component, codec.input_queue_size, size, "input queue size")?;
    }
    let (result, size) = component.get(codec.input_queue_size, 0_i64);
    let input_queue_size = if result == sdk::OK && (1..=MAX_INPUT_QUEUE_SIZE as i64).contains(&size)
    {
        size as usize
    } else {
        const DEFAULT: usize = 16;
        warn!(
            "AMF: could not read the applied input queue size; reserving for the documented default of {DEFAULT}"
        );
        DEFAULT
    };

    let (result, timeout) = component.get(codec.query_timeout, 0_i64);
    let has_query_timeout = result == sdk::OK && timeout > 0;
    info!(
        "AMF: QUERY_TIMEOUT {} (value={timeout})",
        if has_query_timeout {
            "supported"
        } else {
            "not supported"
        }
    );
    if codec.format == Format::Av1 {
        let (result, mode) = component.get(AV1_LATENCY_MODE, -1_i64);
        debug!("AMF: applied AV1 encoding latency mode={mode} (result={result})");
    }
    Ok(Verified {
        input_queue_size,
        has_query_timeout,
    })
}

pub fn set_bitrate(
    component: &Component,
    plan: &Plan,
    applied: &Applied,
    bitrate_kbps: c_int,
) -> bool {
    let codec = &plan.codec;
    let bitrate = i64::from(bitrate_kbps) * 1000;
    let vbv_buffer_size = plan.stream.get_vbv_buffer_size(bitrate);
    let mut changes = vec![(codec.target_bitrate, bitrate, "target bitrate")];
    if applied.rate_control.is_some() {
        changes.push((codec.peak_bitrate, bitrate, "peak bitrate"));
        changes.push((codec.vbv_buffer_size, vbv_buffer_size, "VBV buffer"));
    }
    if applied.caps_frame_size {
        changes.push((
            codec.max_frame_size,
            vbv_buffer_size * 4,
            "maximum frame size",
        ));
    }
    let mut complete = true;
    for (name, value, label) in changes {
        let result = component.set(name, value);
        if result != sdk::OK {
            warn!("AMF: runtime {label} update failed, error: {result}");
            complete = false;
        }
    }
    if complete {
        info!("AMF: bitrate dynamically changed to {bitrate_kbps} Kbps");
    } else {
        warn!("AMF: live bitrate update was incomplete; encoder rebuild required");
    }
    complete
}
