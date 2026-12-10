use std::ffi::{c_char, c_int, c_short, c_uchar};

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvInputHeader {
    pub size: u32,
    pub magic: u32,
}

pub const ENABLE_HAPTICS_MAGIC: u32 = 0x0000000D;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvHapticsPacket {
    pub header: NvInputHeader,
    pub enable: u16,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvKeyboardPacket {
    pub header: NvInputHeader,
    pub flags: c_char,
    pub key_code: c_short,
    pub modifiers: c_char,
    pub zero2: c_short,
}

pub const UTF8_TEXT_EVENT_MAGIC: u32 = 0x00000017;
pub const UTF8_TEXT_EVENT_MAX_COUNT: usize = 32;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvUnicodePacket {
    pub header: NvInputHeader,
    pub text: [u8; UTF8_TEXT_EVENT_MAX_COUNT],
}

pub const MOUSE_MOVE_REL_MAGIC: u32 = 0x00000006;
pub const MOUSE_MOVE_REL_MAGIC_GEN5: u32 = 0x00000007;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvRelMouseMovePacket {
    pub header: NvInputHeader,
    pub delta_x: c_short,
    pub delta_y: c_short,
}

pub const MOUSE_MOVE_ABS_MAGIC: u32 = 0x00000005;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvAbsMouseMovePacket {
    pub header: NvInputHeader,
    pub x: c_short,
    pub y: c_short,
    pub unused: c_short,
    pub width: c_short,
    pub height: c_short,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvMouseButtonPacket {
    pub header: NvInputHeader,
    pub button: u8,
}

pub const CONTROLLER_MAGIC: u32 = 0x0000000A;
pub const C_HEADER_B: c_short = 0x1400;
pub const C_TAIL_A: c_int = 0x0000009C;
pub const C_TAIL_B: c_short = 0x0055;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvControllerPacket {
    pub header: NvInputHeader,
    pub header_b: c_short,
    pub button_flags: c_short,
    pub left_trigger: c_uchar,
    pub right_trigger: c_uchar,
    pub left_stick_x: c_short,
    pub left_stick_y: c_short,
    pub right_stick_x: c_short,
    pub right_stick_y: c_short,
    pub tail_a: c_int,
    pub tail_b: c_short,
}

pub const MULTI_CONTROLLER_MAGIC: u32 = 0x0000000D;
pub const MULTI_CONTROLLER_MAGIC_GEN5: u32 = 0x0000000C;
pub const MC_HEADER_B: c_short = 0x001A;
pub const MC_MID_B: c_short = 0x0014;
pub const MC_TAIL_A: c_short = 0x009C;
pub const MC_TAIL_B: c_short = 0x0055;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvMultiControllerPacket {
    pub header: NvInputHeader,
    pub header_b: c_short,
    pub controller_number: c_short,
    pub active_gamepad_mask: c_short,
    pub mid_b: c_short,
    pub button_flags: c_short,
    pub left_trigger: c_uchar,
    pub right_trigger: c_uchar,
    pub left_stick_x: c_short,
    pub left_stick_y: c_short,
    pub right_stick_x: c_short,
    pub right_stick_y: c_short,
    pub tail_a: c_short,
    pub button_flags2: c_short,
    pub tail_b: c_short,
}

pub const SCROLL_MAGIC: u32 = 0x00000009;
pub const SCROLL_MAGIC_GEN5: u32 = 0x0000000A;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct NvScrollPacket {
    pub header: NvInputHeader,
    pub scroll_amt1: c_short,
    pub scroll_amt2: c_short,
    pub zero3: c_short,
}

pub const SS_HSCROLL_MAGIC: u32 = 0x55000001;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsHscrollPacket {
    pub header: NvInputHeader,
    pub scroll_amount: c_short,
}

pub const SS_TOUCH_MAGIC: u32 = 0x55000002;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsTouchPacket {
    pub header: NvInputHeader,
    pub event_type: u8,
    pub zero: [u8; 1],
    pub rotation: u16,
    pub pointer_id: u32,
    pub x: [u8; 4],
    pub y: [u8; 4],
    pub pressure_or_distance: [u8; 4],
    pub contact_area_major: [u8; 4],
    pub contact_area_minor: [u8; 4],
}

pub const SS_PEN_MAGIC: u32 = 0x55000003;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsPenPacket {
    pub header: NvInputHeader,
    pub event_type: u8,
    pub tool_type: u8,
    pub pen_buttons: u8,
    pub zero: [u8; 1],
    pub x: [u8; 4],
    pub y: [u8; 4],
    pub pressure_or_distance: [u8; 4],
    pub rotation: u16,
    pub tilt: u8,
    pub zero2: [u8; 1],
    pub contact_area_major: [u8; 4],
    pub contact_area_minor: [u8; 4],
}

pub const SS_CONTROLLER_ARRIVAL_MAGIC: u32 = 0x55000004;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsControllerArrivalPacket {
    pub header: NvInputHeader,
    pub controller_number: u8,
    pub r#type: u8,
    pub capabilities: u16,
    pub supported_button_flags: u32,
}

pub const SS_CONTROLLER_TOUCH_MAGIC: u32 = 0x55000005;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsControllerTouchPacket {
    pub header: NvInputHeader,
    pub controller_number: u8,
    pub event_type: u8,
    pub zero: u8,
    pub touchpad_index: u8,
    pub pointer_id: u32,
    pub x: [u8; 4],
    pub y: [u8; 4],
    pub pressure: [u8; 4],
}

pub const SS_CONTROLLER_MOTION_MAGIC: u32 = 0x55000006;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsControllerMotionPacket {
    pub header: NvInputHeader,
    pub controller_number: u8,
    pub motion_type: u8,
    pub zero: [u8; 2],
    pub x: [u8; 4],
    pub y: [u8; 4],
    pub z: [u8; 4],
}

pub const SS_CONTROLLER_BATTERY_MAGIC: u32 = 0x55000007;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsControllerBatteryPacket {
    pub header: NvInputHeader,
    pub controller_number: u8,
    pub battery_state: u8,
    pub battery_percentage: u8,
    pub zero: [u8; 1],
}

pub const SS_TRACKPAD_MAGIC: u32 = 0x55000008;
pub const SS_TRACKPAD_MAX_CONTACTS: usize = 5;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsTrackpadContact {
    pub contact_id: u32,
    pub x: [u8; 4],
    pub y: [u8; 4],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SsTrackpadPacket {
    pub header: NvInputHeader,
    pub contact_count: u8,
    pub zero: [u8; 3],
    pub width: [u8; 4],
    pub height: [u8; 4],
    pub contacts: [SsTrackpadContact; SS_TRACKPAD_MAX_CONTACTS],
    pub timestamp: u32,
}
