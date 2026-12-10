use std::ffi::{CStr, c_char, c_int, c_uchar, c_uint, c_ushort, c_void};

pub const STREAM_CFG_LOCAL: c_int = 0;
pub const STREAM_CFG_REMOTE: c_int = 1;
pub const STREAM_CFG_AUTO: c_int = 2;

pub const COLORSPACE_REC_601: c_int = 0;
pub const COLORSPACE_REC_709: c_int = 1;
pub const COLORSPACE_REC_2020: c_int = 2;

pub const COLOR_RANGE_LIMITED: c_int = 0;
pub const COLOR_RANGE_FULL: c_int = 1;

pub const ENCFLG_NONE: c_int = 0;
pub const ENCFLG_AUDIO: c_int = 0x1;
pub const ENCFLG_VIDEO: c_int = 0x2;
pub const ENCFLG_ALL: c_int = -1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct StreamConfiguration {
    pub width: c_int,
    pub height: c_int,
    pub fps: c_int,
    pub bitrate: c_int,
    pub packet_size: c_int,
    pub streaming_remotely: c_int,
    pub audio_configuration: c_int,
    pub supported_video_formats: c_int,
    pub client_refresh_rate_x100: c_int,
    pub color_space: c_int,
    pub color_range: c_int,
    pub encryption_flags: c_int,
    pub remote_input_aes_key: [c_char; 16],
    pub remote_input_aes_iv: [c_char; 16],
    pub pyrowave_link_mbps: c_int,
    pub pyrowave_pace_mbps: c_int,
}

pub const BUFFER_TYPE_PICDATA: c_int = 0x00;
pub const BUFFER_TYPE_SPS: c_int = 0x01;
pub const BUFFER_TYPE_PPS: c_int = 0x02;
pub const BUFFER_TYPE_VPS: c_int = 0x03;
pub const BUFFER_TYPE_LOST: c_int = 0x04;
pub const BUFFER_TYPE_RECORD_START: c_int = 0x05;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Lentry {
    pub next: *mut Lentry,
    pub data: *mut c_char,
    pub length: c_int,
    pub buffer_type: c_int,
}

pub const FRAME_TYPE_PFRAME: c_int = 0x00;
pub const FRAME_TYPE_IDR: c_int = 0x01;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecodeUnit {
    pub frame_number: c_int,
    pub frame_type: c_int,
    pub frame_host_processing_latency: u16,
    pub receive_time_us: u64,
    pub enqueue_time_us: u64,
    pub presentation_time_us: u64,
    pub rtp_timestamp: u32,
    pub full_length: c_int,
    pub buffer_list: *mut Lentry,
    pub hdr_active: bool,
    pub colorspace: u8,
    pub pyrowave_critical_packets: u16,
}

pub const fn make_audio_configuration(channel_count: c_int, channel_mask: c_int) -> c_int {
    channel_mask << 16 | channel_count << 8 | 0xCA
}

pub const AUDIO_CONFIGURATION_STEREO: c_int = make_audio_configuration(2, 0x3);
pub const AUDIO_CONFIGURATION_51_SURROUND: c_int = make_audio_configuration(6, 0x3F);
pub const AUDIO_CONFIGURATION_71_SURROUND: c_int = make_audio_configuration(8, 0x63F);

pub const fn get_surround_audio_info_from_audio_configuration(audio_configuration: c_int) -> c_int {
    get_channel_mask_from_audio_configuration(audio_configuration) << 16
        | get_channel_count_from_audio_configuration(audio_configuration)
}

pub const fn get_channel_count_from_audio_configuration(audio_configuration: c_int) -> c_int {
    audio_configuration >> 8 & 0xFF
}

pub const fn get_channel_mask_from_audio_configuration(audio_configuration: c_int) -> c_int {
    audio_configuration >> 16 & 0xFFFF
}

pub const AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT: usize = 8;

pub const VIDEO_FORMAT_H264: c_int = 0x0001;
pub const VIDEO_FORMAT_H264_HIGH8_444: c_int = 0x0004;
pub const VIDEO_FORMAT_H265: c_int = 0x0100;
pub const VIDEO_FORMAT_H265_MAIN10: c_int = 0x0200;
pub const VIDEO_FORMAT_H265_REXT8_444: c_int = 0x0400;
pub const VIDEO_FORMAT_H265_REXT10_444: c_int = 0x0800;
pub const VIDEO_FORMAT_AV1_MAIN8: c_int = 0x1000;
pub const VIDEO_FORMAT_AV1_MAIN10: c_int = 0x2000;
pub const VIDEO_FORMAT_AV1_HIGH8_444: c_int = 0x4000;
pub const VIDEO_FORMAT_AV1_HIGH10_444: c_int = 0x8000;
pub const VIDEO_FORMAT_PYROWAVE: c_int = 0x010000;
pub const VIDEO_FORMAT_PYROWAVE_444: c_int = 0x020000;
pub const VIDEO_FORMAT_PYROWAVE_HDR10: c_int = 0x040000;
pub const VIDEO_FORMAT_PYROWAVE_HDR10_444: c_int = 0x080000;

pub const VIDEO_FORMAT_MASK_H264: c_int = 0x000F;
pub const VIDEO_FORMAT_MASK_H265: c_int = 0x0F00;
pub const VIDEO_FORMAT_MASK_AV1: c_int = 0xF000;
pub const VIDEO_FORMAT_MASK_PYROWAVE: c_int = 0x0F0000;
pub const VIDEO_FORMAT_MASK_10BIT: c_int = 0xCAA00;
pub const VIDEO_FORMAT_MASK_YUV444: c_int = 0xACC04;

pub const PYROWAVE_BITSTREAM_ID: &CStr = c"186f0393";
pub const PYROWAVE_FEATURE_RECORD_FRAMING: c_int = 0x1;

pub const CAPABILITY_DIRECT_SUBMIT: c_int = 0x1;
pub const CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC: c_int = 0x2;
pub const CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC: c_int = 0x4;
pub const CAPABILITY_SLOW_OPUS_DECODER: c_int = 0x8;
pub const CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION: c_int = 0x10;
pub const CAPABILITY_PULL_RENDERER: c_int = 0x20;
pub const CAPABILITY_REFERENCE_FRAME_INVALIDATION_AV1: c_int = 0x40;
pub const CAPABILITY_INTRA_REFRESH: c_int = 0x80;

pub const fn capability_slices_per_frame(slices: u8) -> c_int {
    (slices as c_int) << 24
}

pub const DR_OK: c_int = 0;
pub const DR_NEED_IDR: c_int = -1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecoderRendererCallbacks {
    pub setup: Option<
        unsafe extern "C" fn(
            video_format: c_int,
            width: c_int,
            height: c_int,
            redraw_rate: c_int,
            context: *mut c_void,
            dr_flags: c_int,
        ) -> c_int,
    >,
    pub start: Option<unsafe extern "C" fn()>,
    pub stop: Option<unsafe extern "C" fn()>,
    pub cleanup: Option<unsafe extern "C" fn()>,
    pub submit_decode_unit: Option<unsafe extern "C" fn(decode_unit: *mut DecodeUnit) -> c_int>,
    pub capabilities: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OpusMultistreamConfiguration {
    pub sample_rate: c_int,
    pub channel_count: c_int,
    pub streams: c_int,
    pub coupled_streams: c_int,
    pub samples_per_frame: c_int,
    pub mapping: [c_uchar; AUDIO_CONFIGURATION_MAX_CHANNEL_COUNT],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioRendererCallbacks {
    pub init: Option<
        unsafe extern "C" fn(
            audio_configuration: c_int,
            opus_config: *mut OpusMultistreamConfiguration,
            context: *mut c_void,
            ar_flags: c_int,
        ) -> c_int,
    >,
    pub start: Option<unsafe extern "C" fn()>,
    pub stop: Option<unsafe extern "C" fn()>,
    pub cleanup: Option<unsafe extern "C" fn()>,
    pub decode_and_play_sample:
        Option<unsafe extern "C" fn(sample_data: *mut c_char, sample_length: c_int)>,
    pub capabilities: c_int,
}

pub const STAGE_NONE: c_int = 0;
pub const STAGE_PLATFORM_INIT: c_int = 1;
pub const STAGE_NAME_RESOLUTION: c_int = 2;
pub const STAGE_AUDIO_STREAM_INIT: c_int = 3;
pub const STAGE_RTSP_HANDSHAKE: c_int = 4;
pub const STAGE_CONTROL_STREAM_INIT: c_int = 5;
pub const STAGE_VIDEO_STREAM_INIT: c_int = 6;
pub const STAGE_INPUT_STREAM_INIT: c_int = 7;
pub const STAGE_CONTROL_STREAM_START: c_int = 8;
pub const STAGE_VIDEO_STREAM_START: c_int = 9;
pub const STAGE_AUDIO_STREAM_START: c_int = 10;
pub const STAGE_INPUT_STREAM_START: c_int = 11;
pub const STAGE_MAX: c_int = 12;

pub const ML_ERROR_GRACEFUL_TERMINATION: c_int = 0;
pub const ML_ERROR_NO_VIDEO_TRAFFIC: c_int = -100;
pub const ML_ERROR_NO_VIDEO_FRAME: c_int = -101;
pub const ML_ERROR_UNEXPECTED_EARLY_TERMINATION: c_int = -102;
pub const ML_ERROR_PROTECTED_CONTENT: c_int = -103;
pub const ML_ERROR_FRAME_CONVERSION: c_int = -104;

pub const CONN_STATUS_OKAY: c_int = 0;
pub const CONN_STATUS_POOR: c_int = 1;

pub const DS_EFFECT_PAYLOAD_SIZE: usize = 10;
pub const DS_EFFECT_RIGHT_TRIGGER: u8 = 0x04;
pub const DS_EFFECT_LEFT_TRIGGER: u8 = 0x08;

pub const ML_HOST_CURSOR_CACHE_SIZE: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostCursor {
    pub visible: bool,
    pub x: u16,
    pub y: u16,
    pub display_width: u16,
    pub display_height: u16,
    pub image_id: u64,
    pub system_cursor: u16,
    pub bgra: *const u8,
    pub hot_x: u16,
    pub hot_y: u16,
    pub width: u16,
    pub height: u16,
    pub scale_shift: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnectionListenerCallbacks {
    pub stage_starting: Option<unsafe extern "C" fn(stage: c_int)>,
    pub stage_complete: Option<unsafe extern "C" fn(stage: c_int)>,
    pub stage_failed: Option<unsafe extern "C" fn(stage: c_int, error_code: c_int)>,
    pub connection_started: Option<unsafe extern "C" fn()>,
    pub connection_terminated: Option<unsafe extern "C" fn(error_code: c_int)>,
    pub log_message: Option<unsafe extern "C" fn(format: *const c_char, ...)>,
    pub rumble: Option<
        unsafe extern "C" fn(
            controller_number: c_ushort,
            low_freq_motor: c_ushort,
            high_freq_motor: c_ushort,
        ),
    >,
    pub connection_status_update: Option<unsafe extern "C" fn(connection_status: c_int)>,
    pub set_hdr_mode: Option<unsafe extern "C" fn(hdr_enabled: bool)>,
    pub rumble_triggers: Option<
        unsafe extern "C" fn(
            controller_number: u16,
            left_trigger_motor: u16,
            right_trigger_motor: u16,
        ),
    >,
    pub set_motion_event_state:
        Option<unsafe extern "C" fn(controller_number: u16, motion_type: u8, report_rate_hz: u16)>,
    pub set_controller_led:
        Option<unsafe extern "C" fn(controller_number: u16, r: u8, g: u8, b: u8)>,
    pub set_adaptive_triggers: Option<
        unsafe extern "C" fn(
            controller_number: u16,
            event_flags: u8,
            type_left: u8,
            type_right: u8,
            left: *mut u8,
            right: *mut u8,
        ),
    >,
    pub controller_haptics: Option<
        unsafe extern "C" fn(controller_number: u16, sequence: u32, pcm: *const u8, frames: u16),
    >,
    pub host_cursor: Option<unsafe extern "C" fn(cursor: *const HostCursor)>,
}

pub const SCM_H264: c_int = 0x00000001;
pub const SCM_HEVC: c_int = 0x00000100;
pub const SCM_HEVC_MAIN10: c_int = 0x00000200;
pub const SCM_AV1_MAIN8: c_int = 0x00010000;
pub const SCM_AV1_MAIN10: c_int = 0x00020000;
pub const SCM_H264_HIGH8_444: c_int = 0x00040000;
pub const SCM_HEVC_REXT8_444: c_int = 0x00080000;
pub const SCM_HEVC_REXT10_444: c_int = 0x00100000;
pub const SCM_AV1_HIGH8_444: c_int = 0x00200000;
pub const SCM_AV1_HIGH10_444: c_int = 0x00400000;
pub const SCM_PYROWAVE: c_int = 0x00800000;
pub const SCM_PYROWAVE_444: c_int = 0x01000000;
pub const SCM_PYROWAVE_HDR10: c_int = 0x02000000;
pub const SCM_PYROWAVE_HDR10_444: c_int = 0x04000000;

pub const SCM_MASK_H264: c_int = SCM_H264 | SCM_H264_HIGH8_444;
pub const SCM_MASK_HEVC: c_int = SCM_HEVC | SCM_HEVC_MAIN10 | SCM_HEVC_REXT8_444 | SCM_HEVC_REXT10_444;
pub const SCM_MASK_AV1: c_int = SCM_AV1_MAIN8 | SCM_AV1_MAIN10 | SCM_AV1_HIGH8_444 | SCM_AV1_HIGH10_444;
pub const SCM_MASK_PYROWAVE: c_int =
    SCM_PYROWAVE | SCM_PYROWAVE_444 | SCM_PYROWAVE_HDR10 | SCM_PYROWAVE_HDR10_444;
pub const SCM_MASK_10BIT: c_int = SCM_HEVC_MAIN10
    | SCM_HEVC_REXT10_444
    | SCM_AV1_MAIN10
    | SCM_AV1_HIGH10_444
    | SCM_PYROWAVE_HDR10
    | SCM_PYROWAVE_HDR10_444;
pub const SCM_MASK_YUV444: c_int = SCM_H264_HIGH8_444
    | SCM_HEVC_REXT8_444
    | SCM_HEVC_REXT10_444
    | SCM_AV1_HIGH8_444
    | SCM_AV1_HIGH10_444
    | SCM_PYROWAVE_444
    | SCM_PYROWAVE_HDR10_444;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServerInformation {
    pub address: *const c_char,
    pub server_info_app_version: *const c_char,
    pub server_info_gfe_version: *const c_char,
    pub rtsp_session_url: *const c_char,
    pub server_codec_mode_support: c_int,
}

pub const LI_ERR_UNSUPPORTED: c_int = -5501;

pub const LI_TOUCH_EVENT_HOVER: u8 = 0x00;
pub const LI_TOUCH_EVENT_DOWN: u8 = 0x01;
pub const LI_TOUCH_EVENT_UP: u8 = 0x02;
pub const LI_TOUCH_EVENT_MOVE: u8 = 0x03;
pub const LI_ROT_UNKNOWN: u16 = 0xFFFF;
pub const LI_TOOL_TYPE_PEN: u8 = 0x01;
pub const LI_TILT_UNKNOWN: u8 = 0xFF;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LiTrackpadContact {
    pub contact_id: u32,
    pub x: f32,
    pub y: f32,
}

pub const KEY_ACTION_DOWN: c_char = 0x03;
pub const KEY_ACTION_UP: c_char = 0x04;

pub const BUTTON_ACTION_PRESS: c_char = 0x07;
pub const BUTTON_ACTION_RELEASE: c_char = 0x08;

pub const BUTTON_LEFT: c_int = 0x01;
pub const BUTTON_MIDDLE: c_int = 0x02;
pub const BUTTON_RIGHT: c_int = 0x03;
pub const BUTTON_X1: c_int = 0x04;
pub const BUTTON_X2: c_int = 0x05;

pub const SS_KBE_FLAG_NON_NORMALIZED: c_char = 0x01;
pub const SS_KBE_FLAG_REPEAT: c_char = 0x02;
pub const SS_KBE_FLAG_CLIENT_REPEATS: c_char = 0x04;

pub const MODIFIER_SHIFT: c_char = 0x01;
pub const MODIFIER_CTRL: c_char = 0x02;
pub const MODIFIER_ALT: c_char = 0x04;
pub const MODIFIER_META: c_char = 0x08;
pub const MODIFIER_EXTENDED: c_char = 0x10;

pub const A_FLAG: c_int = 0x1000;
pub const B_FLAG: c_int = 0x2000;
pub const X_FLAG: c_int = 0x4000;
pub const Y_FLAG: c_int = 0x8000;
pub const UP_FLAG: c_int = 0x0001;
pub const DOWN_FLAG: c_int = 0x0002;
pub const LEFT_FLAG: c_int = 0x0004;
pub const RIGHT_FLAG: c_int = 0x0008;
pub const LB_FLAG: c_int = 0x0100;
pub const RB_FLAG: c_int = 0x0200;
pub const PLAY_FLAG: c_int = 0x0010;
pub const BACK_FLAG: c_int = 0x0020;
pub const LS_CLK_FLAG: c_int = 0x0040;
pub const RS_CLK_FLAG: c_int = 0x0080;
pub const SPECIAL_FLAG: c_int = 0x0400;
pub const PADDLE1_FLAG: c_int = 0x010000;
pub const PADDLE2_FLAG: c_int = 0x020000;
pub const PADDLE3_FLAG: c_int = 0x040000;
pub const PADDLE4_FLAG: c_int = 0x080000;
pub const TOUCHPAD_FLAG: c_int = 0x100000;
pub const MISC_FLAG: c_int = 0x200000;

pub const LI_CTYPE_UNKNOWN: u8 = 0x00;
pub const LI_CTYPE_XBOX: u8 = 0x01;
pub const LI_CTYPE_PS: u8 = 0x02;
pub const LI_CTYPE_NINTENDO: u8 = 0x03;
pub const LI_CTYPE_STEAM: u8 = 0x04;

pub const LI_CCAP_ANALOG_TRIGGERS: u16 = 0x01;
pub const LI_CCAP_RUMBLE: u16 = 0x02;
pub const LI_CCAP_TRIGGER_RUMBLE: u16 = 0x04;
pub const LI_CCAP_TOUCHPAD: u16 = 0x08;
pub const LI_CCAP_ACCEL: u16 = 0x10;
pub const LI_CCAP_GYRO: u16 = 0x20;
pub const LI_CCAP_BATTERY_STATE: u16 = 0x40;
pub const LI_CCAP_RGB_LED: u16 = 0x80;
pub const LI_CCAP_DUAL_TOUCHPAD: u16 = 0x100;

pub const LI_MOTION_TYPE_ACCEL: u8 = 0x01;
pub const LI_MOTION_TYPE_GYRO: u8 = 0x02;

pub const LI_BATTERY_STATE_UNKNOWN: u8 = 0x00;
pub const LI_BATTERY_STATE_DISCHARGING: u8 = 0x02;
pub const LI_BATTERY_STATE_CHARGING: u8 = 0x03;
pub const LI_BATTERY_PERCENTAGE_UNKNOWN: u8 = 0xFF;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtpAudioStats {
    pub packet_count_audio: u32,
    pub packet_count_fec: u32,
    pub packet_count_fec_recovered: u32,
    pub packet_count_fec_failed: u32,
    pub packet_count_oos: u32,
    pub packet_count_invalid: u32,
    pub packet_count_fec_invalid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtpVideoStats {
    pub packet_count_video: u32,
    pub packet_count_fec: u32,
    pub packet_count_fec_recovered: u32,
    pub packet_count_fec_failed: u32,
    pub packet_count_oos: u32,
    pub packet_count_invalid: u32,
    pub packet_count_fec_invalid: u32,
}

pub const ML_PORT_INDEX_TCP_47984: c_int = 0;
pub const ML_PORT_INDEX_TCP_47989: c_int = 1;
pub const ML_PORT_INDEX_TCP_48010: c_int = 2;
pub const ML_PORT_INDEX_UDP_47998: c_int = 8;
pub const ML_PORT_INDEX_UDP_47999: c_int = 9;
pub const ML_PORT_INDEX_UDP_48000: c_int = 10;
pub const ML_PORT_INDEX_UDP_48010: c_int = 11;

pub const ML_PORT_FLAG_TCP_47984: c_uint = 0x0001;
pub const ML_PORT_FLAG_TCP_47989: c_uint = 0x0002;
pub const ML_PORT_FLAG_TCP_48010: c_uint = 0x0004;
pub const ML_PORT_FLAG_UDP_47998: c_uint = 0x0100;
pub const ML_PORT_FLAG_UDP_47999: c_uint = 0x0200;
pub const ML_PORT_FLAG_UDP_48000: c_uint = 0x0400;
pub const ML_PORT_FLAG_UDP_48010: c_uint = 0x0800;

pub const ML_TEST_RESULT_INCONCLUSIVE: c_uint = 0xFFFFFFFF;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsHdrChromaticity {
    pub x: u16,
    pub y: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsHdrMetadata {
    pub display_primaries: [SsHdrChromaticity; 3],
    pub white_point: SsHdrChromaticity,
    pub max_display_luminance: u16,
    pub min_display_luminance: u16,
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
    pub max_full_frame_luminance: u16,
}

pub const LI_FF_PEN_TOUCH_EVENTS: u32 = 0x01;
pub const LI_FF_CONTROLLER_TOUCH_EVENTS: u32 = 0x02;
pub const LI_FF_TRACKPAD_EVENTS: u32 = 0x04;
pub const LI_FF_CLIENT_KEY_REPEAT: u32 = 0x08;
