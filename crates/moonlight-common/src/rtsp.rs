use std::ffi::{c_char, c_int};

pub const RTSP_ERROR_SUCCESS: c_int = 0;

#[repr(C)]
pub struct OptionItem {
    pub flags: c_char,
    pub option: *mut c_char,
    pub content: *mut c_char,
    pub next: *mut OptionItem,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtspRequestFields {
    pub command: *mut c_char,
    pub target: *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtspResponseFields {
    pub status_string: *mut c_char,
    pub status_code: c_int,
}

#[repr(C)]
pub union RtspMessageFields {
    pub request: RtspRequestFields,
    pub response: RtspResponseFields,
}

#[repr(C)]
pub struct RtspMessage {
    pub message_type: c_char,
    pub flags: c_char,
    pub sequence_number: c_int,
    pub protocol: *mut c_char,
    pub options: *mut OptionItem,
    pub payload: *mut c_char,
    pub payload_length: c_int,
    pub message_buffer: *mut c_char,
    pub message: RtspMessageFields,
}

unsafe extern "C" {
    pub fn parseRtspMessage(
        msg: *mut RtspMessage,
        rtsp_message: *mut c_char,
        length: c_int,
    ) -> c_int;
    pub fn freeMessage(msg: *mut RtspMessage);
    pub fn getOptionContent(options_head: *mut OptionItem, option: *mut c_char) -> *mut c_char;
}
