//! The NVENC config for a stream and the host's settings

use std::ffi::c_int;

use log::{error, warn};

use super::sdk::{self, Api, Config, Guid, InitializeParams, Status, Vui, set_bits};
use super::{HdrMetadata, Session};
use crate::http::RawStr;
use crate::settings::Nv;

#[derive(Clone, Copy, PartialEq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub fn get_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    pub fn get_guid(self) -> Guid {
        match self {
            Self::H264 => sdk::CODEC_H264,
            Self::Hevc => sdk::CODEC_HEVC,
            Self::Av1 => sdk::CODEC_AV1,
        }
    }

    pub fn is_supported_by(self, api: &Api) -> bool {
        self != Self::Av1 || api.is_at_least(12, 1)
    }
}

#[repr(C)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Stream {
    pub width: c_int,
    pub height: c_int,
    pub framerate: c_int,
    framerate_num: c_int,
    framerate_den: c_int,
    pub bitrate_kbps: c_int,
    slices_per_frame: c_int,
    reference_frames: c_int,
    pub video_format: c_int,
    colorspace: c_int,
    full_range: bool,
    pub ten_bit: bool,
    pub yuv444: bool,
    intra_refresh: bool,
    /// Whether the client asked for the quality ceiling
    pub efficient: bool,
    /// The client a desk is open for, empty without one
    pub desk_client: RawStr,
}

impl Stream {
    #[cfg(windows)]
    pub fn new(params: &crate::video::backend::EncodeParams) -> Self {
        use crate::video::backend::{PixelFormat, Rational};

        let config = params.config;
        let framerate = crate::win_capture::get_exact_frame_rate(config).unwrap_or(Rational {
            numerator: config.framerate,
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
            ten_bit: matches!(params.pixels, PixelFormat::P010 | PixelFormat::Yuv444p16),
            yuv444: matches!(params.pixels, PixelFormat::Ayuv | PixelFormat::Yuv444p16),
            intra_refresh: config.has_intra_refresh,
            efficient: config.is_efficient,
            desk_client: config.desk_client.as_str().into(),
        }
    }

    pub fn get_codec(&self) -> Option<Codec> {
        match self.video_format {
            0 => Some(Codec::H264),
            1 => Some(Codec::Hevc),
            2 => Some(Codec::Av1),
            _ => None,
        }
    }

    pub fn get_format(&self) -> i32 {
        match (self.yuv444, self.ten_bit) {
            (false, false) => sdk::FORMAT_NV12,
            (false, true) => sdk::FORMAT_P010,
            (true, false) => sdk::FORMAT_AYUV,
            (true, true) => sdk::FORMAT_YUV444_10BIT,
        }
    }

    /// Primaries, transfer and matrix as in the VUI
    fn get_color(&self) -> [i32; 3] {
        match self.colorspace {
            0 => [6, 6, 6],
            1 => [1, 1, 1],
            2 => [9, 14, 9],
            _ => [9, TRANSFER_PQ, 9],
        }
    }

    pub fn is_pq(&self) -> bool {
        self.get_color()[1] == TRANSFER_PQ
    }

    fn fill_vui(&self, vui: &mut Vui) {
        vui.signal_type_present = 1;
        vui.video_format = 5; // unspecified
        vui.full_range = self.full_range.into();
        vui.colour_description_present = 1;
        [vui.primaries, vui.transfer, vui.matrix] = self.get_color();
        vui.chroma_location_present = (!self.yuv444).into();
        vui.chroma_location_top = 0;
        vui.chroma_location_bottom = 0;
        // This is critical for low decoding latency on certain devices
        vui.bitstream_restriction = 1;
    }
}

const TRANSFER_PQ: i32 = 16;

/// What a stream asks of the encoder over the host's settings
#[derive(Clone, Copy, Default)]
pub struct Quality {
    pub has_ceiling: bool,
    #[cfg(windows)]
    pub background_qp: i32,
}

impl Quality {
    #[cfg(windows)]
    pub fn select(stream: &Stream, settings: &Nv) -> Self {
        let client = String::from_utf8_lossy(unsafe { stream.desk_client.as_bytes() });
        let Some(options) = crate::desk::get_options(&client) else {
            if stream.efficient {
                log::info!("Encoder: quality ceiling");
            }
            return Self {
                has_ceiling: stream.efficient,
                background_qp: 0,
            };
        };
        let quality = Self {
            has_ceiling: options.efficient,
            background_qp: options.background_qp,
        };
        let mut extra = String::new();
        if quality.has_ceiling {
            extra += ", quality ceiling";
        }
        if quality.background_qp > 0 {
            extra += &format!(", background windows +{} QP", quality.background_qp);
        }
        log::info!("Desk encoder: preset {}{extra}", settings.quality_preset);
        quality
    }
}

pub struct Plan<'a> {
    pub stream: &'a Stream,
    pub settings: &'a Nv,
    pub quality: Quality,
    pub codec: Codec,
    pub hdr: Option<&'a HdrMetadata>,
}

pub struct Built {
    pub config: Config,
    pub reference_frames: u32,
    pub has_custom_vbv: bool,
    pub can_invalidate: bool,
    pub split_status: &'static str,
}

impl Plan<'_> {
    fn get_capability(&self, session: &Session, capability: i32) -> i32 {
        session
            .get_capability(self.codec.get_guid(), capability)
            .unwrap_or_else(|e| {
                warn!("NvEnc: NvEncGetEncodeCaps() failed after API selection: {e}");
                0
            })
    }

    pub fn get_engine_count(&self, session: &Session) -> i32 {
        self.get_capability(session, sdk::CAPS_ENCODER_ENGINES)
    }

    /// Whether the driver has to take our config for the picture to be right
    pub fn needs_hdr_config(&self, api: &Api) -> bool {
        self.stream.is_pq() && self.hdr.is_some() && has_hdr_metadata(api)
    }

    pub fn get_preset(&self) -> (usize, Guid) {
        let number = self.settings.quality_preset.clamp(1, 7) as usize;
        (number, sdk::PRESETS[number - 1])
    }

    pub fn create_params(&self, api: &Api, is_async: bool) -> InitializeParams {
        let stream = self.stream;
        let mut params = api.create_initialize_params();
        params.codec = self.codec.get_guid();
        params.preset = self.get_preset().1;
        params.tuning = sdk::TUNING_ULTRA_LOW_LATENCY;
        params.enable_picture_type_decision = 1;
        params.enable_async = is_async.into();
        params.width = stream.width as u32;
        params.display_width = params.width;
        params.height = stream.height as u32;
        params.display_height = params.height;
        params.framerate_num = stream.framerate_num as u32;
        params.framerate_den = stream.framerate_den as u32;
        params
    }

    fn select_split(&self, api: &Api, params: &mut InitializeParams) -> &'static str {
        if self.codec == Codec::H264 {
            return "split-frame=n/a";
        }
        if !api.is_at_least(12, 1) {
            return "split-frame=disabled(api<12.1)";
        }
        let (mode, status) = match self.settings.split_encode_mode {
            1 => (1, "split-frame=forced"),
            2 => (15, "split-frame=disabled"),
            _ => (0, "split-frame=auto"),
        };
        set_bits(&mut params.flags, 5, 4, mode);
        status
    }

    /// Changes only what the stream needs in the preset's config
    pub fn build(
        &self,
        session: &Session,
        preset: Option<Config>,
        params: &mut InitializeParams,
        can_invalidate: bool,
    ) -> Built {
        let Self {
            stream,
            settings,
            codec,
            ..
        } = *self;
        let api = session.api;
        let mut config = preset.unwrap_or_else(|| api.create_config());
        config.profile = match codec {
            Codec::H264 if stream.yuv444 => sdk::PROFILE_H264_HIGH_444,
            Codec::H264 => sdk::PROFILE_H264_HIGH,
            Codec::Hevc => sdk::PROFILE_AUTOSELECT,
            Codec::Av1 => sdk::PROFILE_AV1_MAIN,
        };
        config.gop_length = sdk::INFINITE_GOP;
        config.frame_interval_p = 1;

        let bitrate = (stream.bitrate_kbps as u32).wrapping_mul(1000);
        let rate = &mut config.rate_control;
        rate.mode = sdk::RATE_CONTROL_CBR;
        rate.low_delay_key_frame_scale = 1;
        rate.multi_pass = settings.two_pass;
        rate.average_bitrate = bitrate;
        // enableAQ, enableLookahead, zeroReorderDelay
        set_bits(&mut rate.flags, 3, 1, settings.adaptive_quantization.into());
        set_bits(&mut rate.flags, 5, 1, 0);
        set_bits(&mut rate.flags, 9, 1, 1);
        // Stops still areas from being refined further than the eye can tell (bits a slow link lacks).
        // Without it NVENC keeps spending most of the bitrate on a picture that barely changes; with
        // it, a mostly still desktop at 1080p120 took 1.3 instead of 9.2 Mbps at the same encode time.
        // (A slower preset with a quarter-resolution pre-pass, tried on top, added 3.7 ms per frame at
        // 1080p and 12.5 ms at 4K, overshot a 3 or 6 Mbps cap about 2x on moving content for the same
        // QP, and made a 4K desk at 120 fps ~18 ms slower from input to photon, so it is not used.)
        if self.quality.has_ceiling {
            let qp = if codec == Codec::H264 { 24 } else { 26 };
            set_bits(&mut rate.flags, 0, 1, 1);
            rate.min_qp_inter_p = qp;
            rate.min_qp_intra = qp;
        }
        #[cfg(windows)]
        if self.has_regions() {
            rate.qp_map_mode = sdk::QP_MAP_DELTA;
        }
        let has_custom_vbv = self.get_capability(session, sdk::CAPS_CUSTOM_VBV_BUFFER_SIZE) != 0;
        if has_custom_vbv {
            let frame = u64::from(bitrate / stream.framerate.max(1) as u32);
            let percentage = 100 + settings.vbv_percentage_increase.max(0) as u64;
            rate.vbv_buffer_size = (frame * percentage / 100).try_into().unwrap_or(u32::MAX);
        }

        let is_cavlc = codec == Codec::H264
            && (settings.h264_cavlc || self.get_capability(session, sdk::CAPS_CABAC) == 0);
        let mut reference_frames = match stream.reference_frames {
            ..=0 if codec == Codec::Av1 => 8,
            ..=0 => 5,
            count => count as u32,
        };
        let has_references = self.get_capability(session, sdk::CAPS_MULTIPLE_REFERENCE_FRAMES) != 0;
        if !has_references {
            reference_frames = 1;
        }

        let chroma_format = if stream.yuv444 { 3 } else { 1 };
        let bit_depth = if stream.ten_bit { 10 } else { 8 };
        // Before, bit depths are 3 bits (minus 8) in the flags of HEVC and AV1
        let has_bit_depth_fields = api.is_at_least(12, 2);
        let (has_light_level, has_mastering_display) = self
            .hdr
            .filter(|_| self.needs_hdr_config(api))
            .map_or((false, false), |hdr| {
                (hdr.has_light_level(), hdr.has_mastering_display())
            });
        match codec {
            Codec::H264 => {
                let h264 = unsafe { &mut config.codec.h264 };
                // repeatSPSPPS, enableFillerDataInsertion
                set_bits(&mut h264.flags, 12, 1, 1);
                set_bits(&mut h264.flags, 17, 1, 0);
                h264.idr_period = sdk::INFINITE_GOP;
                h264.slice_mode = 3;
                h264.slice_mode_data = stream.slices_per_frame as u32;
                h264.chroma_format = chroma_format;
                h264.entropy_coding = if is_cavlc {
                    sdk::ENTROPY_CAVLC
                } else {
                    sdk::ENTROPY_CABAC
                };
                if has_bit_depth_fields {
                    h264.input_bit_depth = bit_depth;
                    h264.output_bit_depth = bit_depth;
                }
                h264.max_reference_frames = reference_frames;
                h264.l0_reference_frames = 1;
                stream.fill_vui(&mut h264.vui);
                if let Some(is_single_slice) = self.select_intra_refresh(session) {
                    // enableIntraRefresh, outputRecoveryPointSEI, singleSliceIntraRefresh
                    set_bits(&mut h264.flags, 10, 1, 1);
                    set_bits(&mut h264.flags, 9, 1, 1);
                    if is_single_slice {
                        set_bits(&mut h264.flags, 20, 1, 1);
                    }
                    h264.intra_refresh_period = 300;
                    h264.intra_refresh_count = 299;
                }
            }
            Codec::Hevc => {
                let hevc = unsafe { &mut config.codec.hevc };
                // repeatSPSPPS, chromaFormatIDC, enableFillerDataInsertion
                set_bits(&mut hevc.flags, 7, 1, 1);
                set_bits(&mut hevc.flags, 9, 2, chroma_format);
                set_bits(&mut hevc.flags, 14, 1, 0);
                hevc.idr_period = sdk::INFINITE_GOP;
                hevc.slice_mode = 3;
                hevc.slice_mode_data = stream.slices_per_frame as u32;
                #[cfg(windows)]
                if self.has_regions() {
                    // The QP map's unit
                    hevc.max_cu_size = sdk::HEVC_CU_SIZE_32;
                }
                if has_bit_depth_fields {
                    hevc.input_bit_depth = bit_depth;
                    hevc.output_bit_depth = bit_depth;
                } else {
                    set_bits(&mut hevc.flags, 11, 3, bit_depth as u32 - 8);
                }
                hevc.max_reference_frames = reference_frames;
                hevc.l0_reference_frames = 1;
                stream.fill_vui(&mut hevc.vui);
                if self.needs_hdr_config(api) {
                    // outputMaxCll, outputMasteringDisplay
                    set_bits(&mut hevc.flags, 23, 1, has_light_level.into());
                    set_bits(&mut hevc.flags, 24, 1, has_mastering_display.into());
                }
                if let Some(is_single_slice) = self.select_intra_refresh(session) {
                    // enableIntraRefresh, singleSliceIntraRefresh, outputRecoveryPointSEI
                    set_bits(&mut hevc.flags, 8, 1, 1);
                    if is_single_slice {
                        set_bits(&mut hevc.flags, 17, 1, 1);
                    }
                    if api.is_at_least(12, 0) {
                        set_bits(&mut hevc.flags, 18, 1, 1);
                    }
                    hevc.intra_refresh_period = 300;
                    hevc.intra_refresh_count = 299;
                }
            }
            Codec::Av1 => {
                let av1 = unsafe { &mut config.codec.av1 };
                av1.level = sdk::LEVEL_AV1_AUTOSELECT;
                // repeatSeqHdr, chromaFormatIDC, enableBitstreamPadding
                set_bits(&mut av1.flags, 5, 1, 1);
                set_bits(&mut av1.flags, 7, 2, chroma_format);
                set_bits(&mut av1.flags, 9, 1, 0);
                av1.idr_period = sdk::INFINITE_GOP;
                if has_bit_depth_fields {
                    av1.input_bit_depth = bit_depth;
                    av1.output_bit_depth = bit_depth;
                } else {
                    set_bits(&mut av1.flags, 12, 3, bit_depth as u32 - 8);
                    set_bits(&mut av1.flags, 15, 3, bit_depth as u32 - 8);
                }
                [av1.primaries, av1.transfer, av1.matrix] = stream.get_color();
                av1.full_range = stream.full_range.into();
                av1.chroma_sample_position = (!stream.yuv444).into();
                if self.needs_hdr_config(api) {
                    // outputMaxCll, outputMasteringDisplay
                    set_bits(&mut av1.flags, 14, 1, has_light_level.into());
                    set_bits(&mut av1.flags, 15, 1, has_mastering_display.into());
                }
                av1.max_reference_frames = reference_frames;
                av1.forward_references = 1;
                if stream.slices_per_frame > 1 {
                    // NVENC only supports slice counts that are powers of two, so we'll pick powers of two
                    // with bias to rows due to hopefully more similar macroblocks with a row vs a column.
                    let exponent = f64::from(stream.slices_per_frame).log2() / 2.0;
                    av1.tile_rows = exponent.ceil().exp2() as u32;
                    av1.tile_columns = exponent.floor().exp2() as u32;
                }
            }
        }

        Built {
            config,
            reference_frames,
            has_custom_vbv,
            can_invalidate: can_invalidate && has_references,
            split_status: self.select_split(api, params),
        }
    }

    /// Background windows at other quality, H.264 and HEVC only
    #[cfg(windows)]
    pub fn has_regions(&self) -> bool {
        self.quality.background_qp > 0 && self.codec != Codec::Av1
    }

    /// Whether to refresh in a single slice, None without intra refresh
    fn select_intra_refresh(&self, session: &Session) -> Option<bool> {
        if !self.stream.intra_refresh {
            return None;
        }
        if self.get_capability(session, sdk::CAPS_INTRA_REFRESH) == 0 {
            error!(
                "NvEnc: Client asked for intra-refresh but the encoder does not support intra-refresh"
            );
            return None;
        }
        let is_single_slice =
            self.get_capability(session, sdk::CAPS_SINGLE_SLICE_INTRA_REFRESH) != 0;
        if !is_single_slice {
            warn!("NvEnc: Single Slice Intra Refresh not supported");
        }
        Some(is_single_slice)
    }

    pub fn describe(&self, built: &Built, is_async: bool, engines: i32) -> String {
        let mut extra = String::new();
        if is_async {
            extra += " async";
        }
        if self.stream.yuv444 {
            extra += " yuv444";
        }
        if self.stream.ten_bit {
            extra += " 10-bit";
        }
        if self.settings.two_pass != sdk::MULTI_PASS_DISABLED {
            extra += " two-pass";
        }
        if self.settings.vbv_percentage_increase > 0 && built.has_custom_vbv {
            extra += &format!(" vbv+{}", self.settings.vbv_percentage_increase);
        }
        if built.can_invalidate {
            extra += " rfi";
        }
        if self.settings.adaptive_quantization {
            extra += " spatial-aq";
        }
        if self.quality.has_ceiling {
            extra += &format!(" qpmin={}", built.config.rate_control.min_qp_inter_p);
        }
        if engines > 0 {
            extra += &format!(" engines={engines}");
        }
        format!("{extra} {}", built.split_status)
    }
}

/// Earlier versions have the config bits and picture pointers reserved
pub fn has_hdr_metadata(api: &Api) -> bool {
    api.is_at_least(13, 0)
}

/// Whether the driver may just not know the call
pub fn is_rejection(status: Status) -> bool {
    status == Status::INVALID_VERSION || status == Status::UNSUPPORTED_PARAM
}
