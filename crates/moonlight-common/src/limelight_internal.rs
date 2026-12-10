use std::ffi::c_int;

use crate::connection::AppVersionQuad;

pub const SS_ENC_CONTROL_V2: u32 = 0x01;
pub const SS_ENC_VIDEO: u32 = 0x02;
pub const SS_ENC_AUDIO: u32 = 0x04;

pub const CTRL_CHANNEL_GENERIC: u8 = 0x00;
pub const CTRL_CHANNEL_URGENT: u8 = 0x01;
pub const CTRL_CHANNEL_KEYBOARD: u8 = 0x02;
pub const CTRL_CHANNEL_MOUSE: u8 = 0x03;
pub const CTRL_CHANNEL_PEN: u8 = 0x04;
pub const CTRL_CHANNEL_TOUCH: u8 = 0x05;
pub const CTRL_CHANNEL_SERVERCTL: u8 = 0x08;
pub const CTRL_CHANNEL_GAMEPAD_BASE: u8 = 0x10;
pub const CTRL_CHANNEL_SENSOR_BASE: u8 = 0x20;
pub const CTRL_CHANNEL_COUNT: u8 = 0x30;

pub const ML_FF_FEC_STATUS: u32 = 0x01;
pub const ML_FF_SESSION_ID_V1: u32 = 0x02;

pub const UDP_RECV_POLL_TIMEOUT_MS: c_int = 100;
pub const HIGH_AUDIO_BITRATE_THRESHOLD: c_int = 15000;
pub const LOW_AUDIO_BITRATE_TRESHOLD: c_int = 5000;

pub const fn get_magic_byte_from_audio_config(audio_configuration: c_int) -> c_int {
    audio_configuration & 0xFF
}

pub const fn is_before16(x: u16, y: u16) -> bool {
    x.wrapping_sub(y) > u16::MAX / 2
}

pub const fn is_before24(x: u32, y: u32) -> bool {
    x.wrapping_sub(y) & 0xFFFFFF > 0xFFFFFF / 2
}

pub const fn is_before32(x: u32, y: u32) -> bool {
    x.wrapping_sub(y) > u32::MAX / 2
}

pub fn is_app_version_at_least(major: c_int, minor: c_int, patch: c_int) -> bool {
    let quad = unsafe { AppVersionQuad };
    (quad[0], quad[1], quad[2]) >= (major, minor, patch)
}

pub fn is_sunshine() -> bool {
    let quad = unsafe { AppVersionQuad };
    quad[3] < 0
}
