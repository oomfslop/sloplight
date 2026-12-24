//! Bindings for the parts of NVIDIA's NVENC API the encoder uses. Structs have the layout of API
//! 13.0, where older versions differ it's noted in [`Api`].

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fmt::{self, Display, Formatter};
use std::{mem, ptr};

use libloading::Library;
use log::{Level, debug, error, info, log, warn};

mod layout;

/// An API version and what the drivers dispatch struct layouts by, NV_ENC_*_VER of its SDK
pub struct Api {
    pub major: u32,
    pub minor: u32,
    initialize: u32,
    config: u32,
    preset_config: u32,
    reconfigure: u32,
    event: u32,
    picture: u32,
    lock_bitstream: u32,
    register_resource: u32,
    reconfigure_flags_offset: usize,
    qp_map_offset: usize,
}

const EXTENDED: u32 = 1 << 31;

/// Newest first
pub static APIS: [Api; 5] = [
    Api {
        major: 13,
        minor: 0,
        ..V12_2
    },
    V12_2,
    Api {
        minor: 1,
        initialize: 6 << 16 | EXTENDED,
        lock_bitstream: 1 << 16 | EXTENDED,
        ..V12_0
    },
    V12_0,
    Api {
        major: 11,
        config: 7 << 16 | EXTENDED,
        picture: 4 << 16 | EXTENDED,
        lock_bitstream: 1 << 16,
        register_resource: 3 << 16,
        qp_map_offset: 1696,
        ..V12_0
    },
];

const V12_2: Api = Api {
    major: 12,
    minor: 2,
    initialize: 7 << 16 | EXTENDED,
    config: 9 << 16 | EXTENDED,
    preset_config: 5 << 16 | EXTENDED,
    reconfigure: 2 << 16 | EXTENDED,
    event: 2 << 16,
    picture: 7 << 16 | EXTENDED,
    lock_bitstream: 2 << 16 | EXTENDED,
    register_resource: 5 << 16,
    reconfigure_flags_offset: 1808,
    qp_map_offset: 1712,
};

const V12_0: Api = Api {
    major: 12,
    minor: 0,
    initialize: 5 << 16 | EXTENDED,
    config: 8 << 16 | EXTENDED,
    preset_config: 4 << 16 | EXTENDED,
    reconfigure: 1 << 16 | EXTENDED,
    event: 1 << 16,
    picture: 6 << 16 | EXTENDED,
    lock_bitstream: 2 << 16,
    register_resource: 4 << 16,
    reconfigure_flags_offset: 1816,
    qp_map_offset: 1712,
};

impl Display for Api {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl Api {
    pub fn is_at_least(&self, major: u32, minor: u32) -> bool {
        (self.major, self.minor) >= (major, minor)
    }

    fn get_version(&self) -> u32 {
        self.major | self.minor << 24
    }

    fn create<T: Versioned>(&self) -> T {
        let mut value: T = create_zeroed();
        let version = self.get_version() | T::get_revision(self) | 7 << 28;
        unsafe { ptr::from_mut(&mut value).cast::<u32>().write(version) };
        value
    }

    pub fn create_config(&self) -> Config {
        self.create()
    }

    pub fn create_initialize_params(&self) -> InitializeParams {
        self.create()
    }

    pub fn create_picture(&self) -> Picture {
        self.create()
    }

    pub fn create_register_resource(&self) -> RegisterResource {
        self.create()
    }
}

/// # Safety
/// All zeroes must be a valid value
unsafe trait Zeroed: Sized {}

fn create_zeroed<T: Zeroed>() -> T {
    unsafe { mem::zeroed() }
}

/// Has its version in the first 4 bytes
trait Versioned: Zeroed {
    fn get_revision(api: &Api) -> u32;
}

macro_rules! versioned {
    ($($name:ident: $size:literal, $revision:expr;)*) => {$(
        const _: () = assert!(size_of::<$name>() == $size && mem::offset_of!($name, version) == 0);
        unsafe impl Zeroed for $name {}
        impl Versioned for $name {
            fn get_revision(api: &Api) -> u32 {
                let revision: fn(&Api) -> u32 = $revision;
                revision(api)
            }
        }
    )*};
}

versioned! {
    FunctionList: 2552, |_| 2 << 16;
    OpenSession: 1552, |_| 1 << 16;
    CapsParam: 256, |_| 1 << 16;
    // 8 bytes more than from API 12.2 on, whose last 8 are reserved
    InitializeParams: 1808, |api| api.initialize;
    Reconfigure: 1824, |api| api.reconfigure;
    Config: 3584, |api| api.config;
    PresetConfig: 5128, |api| api.preset_config;
    EventParams: 1544, |api| api.event;
    CreateBitstream: 776, |_| 1 << 16;
    MapInput: 1544, |_| 4 << 16;
    Picture: 3360, |api| api.picture;
    // The size in API 12.1, the largest
    LockBitstream: 1552, |api| api.lock_bitstream;
    RegisterResource: 1536, |api| api.register_resource;
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
pub struct Guid(u32, u16, u16, [u8; 8]);

impl Guid {
    const fn new(value: u128) -> Self {
        Self(
            (value >> 96) as u32,
            (value >> 80) as u16,
            (value >> 64) as u16,
            (value as u64).to_be_bytes(),
        )
    }
}

pub const CODEC_H264: Guid = Guid::new(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
pub const CODEC_HEVC: Guid = Guid::new(0x790cdc88_4522_4d7b_9425_bda9975f7603);
pub const CODEC_AV1: Guid = Guid::new(0x0a352289_0aa7_4759_862d_5d15cd16d254);
pub const PROFILE_AUTOSELECT: Guid = Guid::new(0xbfd6f8e7_233c_4341_8b3e_4818523803f4);
pub const PROFILE_H264_HIGH: Guid = Guid::new(0xe7cbc309_4f7a_4b89_af2a_d537c92be310);
pub const PROFILE_H264_HIGH_444: Guid = Guid::new(0x7ac663cb_a598_4960_b844_339b261a7d52);
pub const PROFILE_AV1_MAIN: Guid = Guid::new(0x5f2a39f5_f14e_4f95_9a9e_b76d568fcf97);
/// P1 to P7
pub static PRESETS: [Guid; 7] = [
    Guid::new(0xfc0a8d3e_45f8_4cf8_80c7_298871590ebf),
    Guid::new(0xf581cfb8_88d6_4381_93f0_df13f9c27dab),
    Guid::new(0x36850110_3a07_441f_94d5_3670631f91f6),
    Guid::new(0x90a7b826_df06_4862_b9d2_cd6d73a08681),
    Guid::new(0x21c6e6b4_297a_4cba_998f_b6cbde72ade3),
    Guid::new(0x8e75c279_6299_4ab6_8302_0b215a335cf5),
    Guid::new(0x84848c12_6f71_4c13_931b_53e283f57974),
];

pub const CAPS_CABAC: i32 = 7;
pub const CAPS_WIDTH_MAX: i32 = 16;
pub const CAPS_HEIGHT_MAX: i32 = 17;
pub const CAPS_INTRA_REFRESH: i32 = 25;
pub const CAPS_CUSTOM_VBV_BUFFER_SIZE: i32 = 26;
pub const CAPS_REFERENCE_INVALIDATION: i32 = 28;
#[cfg(windows)]
pub const CAPS_ASYNC_ENCODE: i32 = 30;
pub const CAPS_YUV444: i32 = 33;
pub const CAPS_10BIT: i32 = 39;
pub const CAPS_MULTIPLE_REFERENCE_FRAMES: i32 = 47;
pub const CAPS_ENCODER_ENGINES: i32 = 49;
pub const CAPS_SINGLE_SLICE_INTRA_REFRESH: i32 = 50;

pub const FORMAT_NV12: i32 = 0x1;
pub const FORMAT_P010: i32 = 0x10000;
pub const FORMAT_YUV444_10BIT: i32 = 0x100000;
pub const FORMAT_AYUV: i32 = 0x4000000;

#[cfg(windows)]
pub const DEVICE_DIRECTX: i32 = 0;
pub const DEVICE_CUDA: i32 = 1;

#[cfg(windows)]
pub const RESOURCE_DIRECTX: i32 = 0;
pub const RESOURCE_CUDA_POINTER: i32 = 1;

pub const TUNING_ULTRA_LOW_LATENCY: i32 = 3;
pub const RATE_CONTROL_CBR: i32 = 2;
pub const MULTI_PASS_DISABLED: i32 = 0;
#[cfg(windows)]
pub const QP_MAP_DELTA: i32 = 2;
#[cfg(windows)]
pub const HEVC_CU_SIZE_32: i32 = 3;
pub const ENTROPY_CABAC: i32 = 1;
pub const ENTROPY_CAVLC: i32 = 2;
pub const LEVEL_AV1_AUTOSELECT: u32 = 24;
pub const INFINITE_GOP: u32 = u32::MAX;

pub const PICTURE_FORCE_IDR: u32 = 2;
pub const PICTURE_STRUCT_FRAME: i32 = 1;
pub const PICTURE_TYPE_IDR: i32 = 3;

#[derive(Clone, Copy, PartialEq)]
pub struct Status(i32);

impl Status {
    pub const INVALID_PARAM: Self = Self(8);
    pub const UNSUPPORTED_PARAM: Self = Self(12);
    pub const INVALID_VERSION: Self = Self(15);
    const GENERIC: Self = Self(20);
    const UNIMPLEMENTED: Self = Self(22);
}

impl Display for Status {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        let name = [
            "NV_ENC_SUCCESS",
            "NV_ENC_ERR_NO_ENCODE_DEVICE",
            "NV_ENC_ERR_UNSUPPORTED_DEVICE",
            "NV_ENC_ERR_INVALID_ENCODERDEVICE",
            "NV_ENC_ERR_INVALID_DEVICE",
            "NV_ENC_ERR_DEVICE_NOT_EXIST",
            "NV_ENC_ERR_INVALID_PTR",
            "NV_ENC_ERR_INVALID_EVENT",
            "NV_ENC_ERR_INVALID_PARAM",
            "NV_ENC_ERR_INVALID_CALL",
            "NV_ENC_ERR_OUT_OF_MEMORY",
            "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
            "NV_ENC_ERR_UNSUPPORTED_PARAM",
            "NV_ENC_ERR_LOCK_BUSY",
            "NV_ENC_ERR_NOT_ENOUGH_BUFFER",
            "NV_ENC_ERR_INVALID_VERSION",
            "NV_ENC_ERR_MAP_FAILED",
            "NV_ENC_ERR_NEED_MORE_INPUT",
            "NV_ENC_ERR_ENCODER_BUSY",
            "NV_ENC_ERR_EVENT_NOT_REGISTERD",
            "NV_ENC_ERR_GENERIC",
            "NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY",
            "NV_ENC_ERR_UNIMPLEMENTED",
            "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
            "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
            "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
            "NV_ENC_ERR_NEED_MORE_OUTPUT",
        ]
        .get(self.0 as usize);
        match name {
            Some(name) => f.write_str(name),
            None => write!(f, "{}", self.0),
        }
    }
}

fn check(status: i32) -> Result<(), Status> {
    if status == 0 {
        Ok(())
    } else {
        Err(Status(status))
    }
}

pub fn set_bits(word: &mut u32, first: u32, width: u32, value: u32) {
    let mask = ((1 << width) - 1) << first;
    *word = *word & !mask | value << first & mask;
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vui {
    overscan: [u32; 2],
    pub signal_type_present: u32,
    pub video_format: i32,
    pub full_range: u32,
    pub colour_description_present: u32,
    pub primaries: i32,
    pub transfer: i32,
    pub matrix: i32,
    pub chroma_location_present: u32,
    pub chroma_location_top: u32,
    pub chroma_location_bottom: u32,
    pub bitstream_restriction: u32,
    reserved: [u32; 15],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct H264Config {
    pub flags: u32,
    reserved1: u32,
    pub idr_period: u32,
    reserved2: [u32; 8],
    pub entropy_coding: i32,
    reserved3: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_count: u32,
    pub max_reference_frames: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub vui: Vui,
    reserved4: [u32; 2],
    pub chroma_format: u32,
    reserved5: [u32; 2],
    pub l0_reference_frames: i32,
    reserved6: u32,
    pub output_bit_depth: i32,
    pub input_bit_depth: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HevcConfig {
    reserved1: [u32; 3],
    pub max_cu_size: i32,
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_count: u32,
    pub max_reference_frames: u32,
    reserved2: [u32; 4],
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    reserved3: u32,
    pub vui: Vui,
    reserved4: [u32; 2],
    pub l0_reference_frames: i32,
    reserved5: [u32; 3],
    pub output_bit_depth: i32,
    pub input_bit_depth: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Av1Config {
    pub level: u32,
    reserved1: [u32; 3],
    pub flags: u32,
    pub idr_period: u32,
    reserved2: [u32; 2],
    pub max_reference_frames: u32,
    pub tile_columns: u32,
    pub tile_rows: u32,
    reserved3: [u32; 6],
    pub primaries: i32,
    pub transfer: i32,
    pub matrix: i32,
    pub full_range: u32,
    pub chroma_sample_position: u32,
    reserved4: [u32; 4],
    pub forward_references: i32,
    reserved5: u32,
    pub output_bit_depth: i32,
    pub input_bit_depth: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union CodecConfig {
    pub h264: H264Config,
    pub hevc: HevcConfig,
    pub av1: Av1Config,
    reserved: [u64; 224],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RateControl {
    reserved1: u32,
    pub mode: i32,
    reserved2: [u32; 3],
    pub average_bitrate: u32,
    pub max_bitrate: u32,
    pub vbv_buffer_size: u32,
    reserved3: u32,
    pub flags: u32,
    pub min_qp_inter_p: u32,
    reserved4: u32,
    pub min_qp_intra: u32,
    reserved5: [u32; 10],
    pub low_delay_key_frame_scale: u8,
    reserved6: [u8; 3],
    pub qp_map_mode: i32,
    pub multi_pass: i32,
    reserved7: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Config {
    version: u32,
    pub profile: Guid,
    pub gop_length: u32,
    pub frame_interval_p: i32,
    reserved1: [u32; 3],
    pub rate_control: RateControl,
    pub codec: CodecConfig,
    reserved2: [u64; 203],
}

#[repr(C)]
struct PresetConfig {
    version: u32,
    reserved1: u32,
    config: Config,
    reserved2: [u64; 192],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InitializeParams {
    version: u32,
    pub codec: Guid,
    pub preset: Guid,
    pub width: u32,
    pub height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub framerate_num: u32,
    pub framerate_den: u32,
    pub enable_async: u32,
    pub enable_picture_type_decision: u32,
    pub flags: u32,
    reserved1: [u32; 4],
    config: *mut Config,
    reserved2: [u32; 10],
    pub tuning: i32,
    reserved3: [u64; 208],
}

#[repr(C)]
struct Reconfigure {
    version: u32,
    reserved: u32,
    initialize: InitializeParams,
    tail: [u32; 2],
}

#[repr(C)]
struct OpenSession {
    version: u32,
    device_type: i32,
    device: *mut c_void,
    reserved1: *mut c_void,
    api_version: u32,
    reserved2: [u64; 190],
}

#[repr(C)]
struct CapsParam {
    version: u32,
    capability: i32,
    reserved: [u32; 62],
}

#[repr(C)]
struct EventParams {
    version: u32,
    reserved1: u32,
    event: *mut c_void,
    reserved2: [u64; 191],
}

#[repr(C)]
struct CreateBitstream {
    version: u32,
    reserved1: [u32; 3],
    bitstream: *mut c_void,
    reserved2: [u64; 94],
}

#[repr(C)]
pub struct MapInput {
    version: u32,
    reserved1: [u32; 3],
    registered: *mut c_void,
    pub resource: *mut c_void,
    pub format: i32,
    reserved2: [u64; 188],
}

#[repr(C)]
pub struct Picture {
    version: u32,
    pub width: u32,
    pub height: u32,
    reserved1: u32,
    pub flags: u32,
    reserved2: u32,
    pub timestamp: u64,
    reserved3: u64,
    pub input: *mut c_void,
    pub bitstream: *mut c_void,
    pub event: *mut c_void,
    pub format: i32,
    pub structure: i32,
    reserved4: u64,
    codec: [*const c_void; 17],
    reserved5: [u64; 393],
}

impl Picture {
    pub fn set_hevc_light_level(&mut self, value: *const ContentLightLevel) {
        self.codec[15] = value.cast();
    }

    pub fn set_hevc_mastering_display(&mut self, value: *const MasteringDisplay) {
        self.codec[16] = value.cast();
    }

    pub fn set_av1_light_level(&mut self, value: *const ContentLightLevel) {
        self.codec[11] = value.cast();
    }

    pub fn set_av1_mastering_display(&mut self, value: *const MasteringDisplay) {
        self.codec[12] = value.cast();
    }

    /// The map must outlive the picture's submission
    #[cfg(windows)]
    pub fn set_qp_map(&mut self, api: &Api, map: &[i8]) {
        unsafe {
            let field = ptr::from_mut(self).cast::<u8>().add(api.qp_map_offset);
            field.cast::<*const i8>().write(map.as_ptr());
            field.add(8).cast::<u32>().write(map.len() as u32);
        }
    }
}

#[repr(C)]
#[derive(Default)]
pub struct MasteringDisplay {
    pub green: [u16; 2],
    pub blue: [u16; 2],
    pub red: [u16; 2],
    pub white: [u16; 2],
    pub max_luma: u32,
    pub min_luma: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct ContentLightLevel {
    pub max_content: u16,
    pub max_frame_average: u16,
}

#[repr(C)]
pub struct LockBitstream {
    version: u32,
    flags: u32,
    bitstream: *mut c_void,
    reserved1: [u32; 5],
    size: u32,
    pub timestamp: u64,
    reserved2: u64,
    data: *const u8,
    pub picture_type: i32,
    reserved3: u32,
    pub average_qp: u32,
    reserved4: [u64; 184],
}

impl LockBitstream {
    pub fn get_data(&self) -> &[u8] {
        if self.data.is_null() || self.size == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.data, self.size as usize) }
    }
}

#[repr(C)]
pub struct RegisterResource {
    version: u32,
    pub kind: i32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    reserved1: u32,
    pub resource: *mut c_void,
    registered: *mut c_void,
    pub format: i32,
    reserved2: [u32; 373],
}

#[repr(C)]
struct FunctionList {
    version: u32,
    reserved1: u32,
    reserved2: usize,
    get_codec_count: Option<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>,
    reserved3: [usize; 2],
    get_codecs: Option<unsafe extern "system" fn(*mut c_void, *mut Guid, u32, *mut u32) -> i32>,
    reserved4: [usize; 2],
    get_capability:
        Option<unsafe extern "system" fn(*mut c_void, Guid, *mut CapsParam, *mut c_int) -> i32>,
    reserved5: [usize; 2],
    get_preset_config:
        Option<unsafe extern "system" fn(*mut c_void, Guid, Guid, *mut PresetConfig) -> i32>,
    initialize: Option<unsafe extern "system" fn(*mut c_void, *mut InitializeParams) -> i32>,
    reserved6: [usize; 2],
    create_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut CreateBitstream) -> i32>,
    destroy_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    encode: Option<unsafe extern "system" fn(*mut c_void, *mut Picture) -> i32>,
    lock_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut LockBitstream) -> i32>,
    unlock_bitstream: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    reserved7: [usize; 4],
    register_event: Option<unsafe extern "system" fn(*mut c_void, *mut EventParams) -> i32>,
    unregister_event: Option<unsafe extern "system" fn(*mut c_void, *mut EventParams) -> i32>,
    map_input: Option<unsafe extern "system" fn(*mut c_void, *mut MapInput) -> i32>,
    unmap_input: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    destroy: Option<unsafe extern "system" fn(*mut c_void) -> i32>,
    invalidate_reference: Option<unsafe extern "system" fn(*mut c_void, u64) -> i32>,
    open_session: Option<unsafe extern "system" fn(*mut OpenSession, *mut *mut c_void) -> i32>,
    register_resource: Option<unsafe extern "system" fn(*mut c_void, *mut RegisterResource) -> i32>,
    unregister_resource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
    reconfigure: Option<unsafe extern "system" fn(*mut c_void, *mut Reconfigure) -> i32>,
    reserved8: [usize; 4],
    get_last_error: Option<unsafe extern "system" fn(*mut c_void) -> *const c_char>,
    set_cuda_streams:
        Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32>,
    get_preset_config_ex:
        Option<unsafe extern "system" fn(*mut c_void, Guid, Guid, i32, *mut PresetConfig) -> i32>,
    reserved9: [usize; 278],
}

fn open_library(name: &str) -> Option<Library> {
    #[cfg(windows)]
    let library = {
        use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
        unsafe { Library::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32) }.map(Into::into)
    };
    #[cfg(not(windows))]
    let library = unsafe { Library::new(name) };
    // Expected on Windows hosts without an NVIDIA GPU
    let level = if cfg!(windows) {
        Level::Debug
    } else {
        Level::Error
    };
    library
        .inspect_err(|e| log!(level, "NvEnc: couldn't load {name}: {e}"))
        .ok()
}

/// NVIDIA's encoder library, must outlive the sessions it creates
pub struct Nvenc {
    library: Library,
    max_version: Option<(u32, u32)>,
}

impl Nvenc {
    pub fn load() -> Option<Self> {
        let library = open_library(if cfg!(windows) {
            "nvEncodeAPI64.dll"
        } else {
            "libnvidia-encode.so.1"
        })?;
        let mut version = 0;
        let result = unsafe {
            library.get::<unsafe extern "system" fn(*mut u32) -> i32>(
                b"NvEncodeAPIGetMaxSupportedVersion\0",
            )
        }
        .map(|get| unsafe { get(&mut version) });
        let max_version =
            (result.is_ok_and(|status| status == 0)).then_some((version >> 4, version & 0xf));
        match max_version {
            Some((major, minor)) => {
                info!(
                    "NvEnc: driver supports up to API {major}.{minor}, compiled SDK {}",
                    APIS[0]
                );
            }
            None if cfg!(windows) => {
                warn!("NvEnc: NvEncodeAPIGetMaxSupportedVersion() failed");
            }
            None => {
                error!("NvEnc: NvEncodeAPIGetMaxSupportedVersion() failed");
                return None;
            }
        }
        Some(Self {
            library,
            max_version,
        })
    }

    pub fn create_session(&self, api: &'static Api) -> Result<Session, Status> {
        if self
            .max_version
            .is_some_and(|max| (api.major, api.minor) > max)
        {
            return Err(Status::INVALID_VERSION);
        }
        let mut functions: Box<FunctionList> = Box::new(api.create());
        let create = unsafe {
            self.library
                .get::<unsafe extern "system" fn(*mut FunctionList) -> i32>(
                    b"NvEncodeAPICreateInstance\0",
                )
        }
        .map_err(|e| {
            error!("NvEnc: no NvEncodeAPICreateInstance(): {e}");
            Status::GENERIC
        })?;
        check(unsafe { create(&mut *functions) }).inspect_err(|&status| {
            if status == Status::INVALID_VERSION {
                debug!("NvEnc: NvEncodeAPICreateInstance() rejected API {api}");
            } else {
                error!("NvEnc: NvEncodeAPICreateInstance() failed: {status}");
            }
        })?;
        Ok(Session {
            api,
            functions,
            handle: ptr::null_mut(),
        })
    }
}

/// An encoder session. Not destroyed on drop, that can fail.
pub struct Session {
    pub api: &'static Api,
    functions: Box<FunctionList>,
    handle: *mut c_void,
}

macro_rules! call {
    ($session:ident.$name:ident($($argument:expr),*)) => {
        match $session.functions.$name {
            Some(function) => check(unsafe { function($session.handle $(, $argument)*) }),
            None => Err(Status::UNIMPLEMENTED),
        }
    };
}

impl Session {
    pub fn is_open(&self) -> bool {
        !self.handle.is_null()
    }

    /// A failed one can leave a session to destroy
    pub fn open(&mut self, device_type: i32, device: *mut c_void) -> Result<(), Status> {
        let mut params: OpenSession = self.api.create();
        params.device_type = device_type;
        params.device = device;
        params.api_version = self.api.get_version();
        let open = self.functions.open_session.ok_or(Status::UNIMPLEMENTED)?;
        check(unsafe { open(&mut params, &mut self.handle) })
    }

    /// Nothing to do if it isn't open
    pub fn destroy(&mut self) -> Result<(), Status> {
        if self.is_open() {
            call!(self.destroy())?;
            self.handle = ptr::null_mut();
        }
        Ok(())
    }

    pub fn has_codec(&self, codec: Guid) -> Result<bool, Status> {
        let mut count = 0;
        call!(self.get_codec_count(&mut count))?;
        let mut codecs = vec![Guid::new(0); count as usize];
        call!(self.get_codecs(codecs.as_mut_ptr(), count, &mut count))?;
        Ok(codecs.contains(&codec))
    }

    pub fn get_capability(&self, codec: Guid, capability: i32) -> Result<i32, Status> {
        let mut params: CapsParam = self.api.create();
        params.capability = capability;
        let mut value = 0;
        call!(self.get_capability(codec, &mut params, &mut value))?;
        Ok(value)
    }

    /// With a tuning, or by the older call that takes none
    pub fn get_preset_config(
        &self,
        codec: Guid,
        preset: Guid,
        tuning: Option<i32>,
    ) -> Result<Config, Status> {
        let mut params: Box<PresetConfig> = Box::new(self.api.create());
        params.config = self.api.create_config();
        match tuning {
            Some(tuning) => call!(self.get_preset_config_ex(codec, preset, tuning, &mut *params)),
            None => call!(self.get_preset_config(codec, preset, &mut *params)),
        }?;
        Ok(params.config)
    }

    /// Without a config the driver uses the preset's
    pub fn initialize(
        &self,
        params: &mut InitializeParams,
        config: Option<&mut Config>,
    ) -> Result<(), Status> {
        params.config = config.map_or(ptr::null_mut(), ptr::from_mut);
        let result = call!(self.initialize(params));
        params.config = ptr::null_mut();
        result
    }

    pub fn reconfigure(
        &self,
        params: &InitializeParams,
        config: &mut Config,
        restart: bool,
    ) -> Result<(), Status> {
        let mut reconfigure: Reconfigure = self.api.create();
        reconfigure.initialize = *params;
        reconfigure.initialize.config = config;
        // resetEncoder and forceIDR
        let flags = if restart { 0b11 } else { 0 };
        unsafe {
            ptr::from_mut(&mut reconfigure)
                .cast::<u8>()
                .add(self.api.reconfigure_flags_offset)
                .cast::<u32>()
                .write(flags);
        }
        call!(self.reconfigure(&mut reconfigure))
    }

    pub fn get_last_error(&self) -> Option<String> {
        let get = self.functions.get_last_error?;
        let message = unsafe { get(self.handle) };
        if message.is_null() {
            return None;
        }
        let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        (!message.is_empty()).then(|| message.into_owned())
    }

    pub fn register_event(&self, event: *mut c_void) -> Result<(), Status> {
        let mut params: EventParams = self.api.create();
        params.event = event;
        call!(self.register_event(&mut params))
    }

    pub fn unregister_event(&self, event: *mut c_void) -> Result<(), Status> {
        let mut params: EventParams = self.api.create();
        params.event = event;
        call!(self.unregister_event(&mut params))
    }

    pub fn create_bitstream(&self) -> Result<*mut c_void, Status> {
        let mut params: CreateBitstream = self.api.create();
        call!(self.create_bitstream(&mut params))?;
        Ok(params.bitstream)
    }

    pub fn destroy_bitstream(&self, bitstream: *mut c_void) -> Result<(), Status> {
        call!(self.destroy_bitstream(bitstream))
    }

    pub fn register_resource(
        &self,
        resource: &mut RegisterResource,
    ) -> Result<*mut c_void, Status> {
        call!(self.register_resource(resource))?;
        Ok(resource.registered)
    }

    pub fn unregister_resource(&self, registered: *mut c_void) -> Result<(), Status> {
        call!(self.unregister_resource(registered))
    }

    pub fn map_input(&self, registered: *mut c_void) -> Result<MapInput, Status> {
        let mut params: MapInput = self.api.create();
        params.registered = registered;
        call!(self.map_input(&mut params))?;
        Ok(params)
    }

    pub fn unmap_input(&self, resource: *mut c_void) -> Result<(), Status> {
        call!(self.unmap_input(resource))
    }

    pub fn encode(&self, picture: &mut Picture) -> Result<(), Status> {
        call!(self.encode(picture))
    }

    /// Its data is valid until [`Self::unlock_bitstream`]
    pub fn lock_bitstream(
        &self,
        bitstream: *mut c_void,
        wait: bool,
    ) -> Result<LockBitstream, Status> {
        let mut params: LockBitstream = self.api.create();
        params.bitstream = bitstream;
        params.flags = (!wait).into();
        call!(self.lock_bitstream(&mut params))?;
        Ok(params)
    }

    pub fn unlock_bitstream(&self, bitstream: *mut c_void) -> Result<(), Status> {
        call!(self.unlock_bitstream(bitstream))
    }

    pub fn invalidate_reference(&self, timestamp: u64) -> Result<(), Status> {
        call!(self.invalidate_reference(timestamp))
    }

    /// The driver keeps the pointer. None if it lacks the call.
    #[cfg(target_os = "linux")]
    pub fn set_cuda_stream(&self, stream: *mut *mut c_void) -> Option<Result<(), Status>> {
        self.functions.set_cuda_streams?;
        Some(call!(self.set_cuda_streams(stream.cast(), stream.cast())))
    }
}

pub const CUDA_MEMORY_DEVICE: u32 = 2;
pub const CUDA_MEMORY_ARRAY: u32 = 3;

#[repr(C)]
pub struct CudaCopy {
    source_x: usize,
    source_y: usize,
    pub source_type: u32,
    pub source_host: *const c_void,
    pub source_device: u64,
    pub source_array: *mut c_void,
    pub source_pitch: usize,
    destination_x: usize,
    destination_y: usize,
    pub destination_type: u32,
    destination_host: *mut c_void,
    pub destination_device: u64,
    pub destination_array: *mut c_void,
    pub destination_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

unsafe impl Zeroed for CudaCopy {}

impl CudaCopy {
    pub fn new() -> Self {
        create_zeroed()
    }
}

macro_rules! cuda {
    ($(#[$meta:meta])* $functions:ident {
        $($(#[$cfg:meta])? $name:ident = $symbol:literal($($argument:ty),*);)*
    }) => {
        $(#[$meta])*
        pub struct $functions {
            $($(#[$cfg])? pub $name: unsafe extern "system" fn($($argument),*) -> i32,)*
            _library: Library,
        }

        impl $functions {
            pub fn load() -> Option<Self> {
                let name = if cfg!(windows) { "nvcuda.dll" } else { "libcuda.so.1" };
                let library = open_library(name)?;
                let load = move || -> Result<_, libloading::Error> {
                    Ok(Self {
                        $($(#[$cfg])? $name: unsafe {
                            *library.get(concat!($symbol, "\0").as_bytes())?
                        },)*
                        _library: library,
                    })
                };
                load()
                    .inspect_err(|e| error!("NvEnc: missing CUDA functions in {name}: {e}"))
                    .ok()
            }
        }
    };
}

cuda! {
    /// The calls return 0 on success
    Cuda {
        init = "cuInit"(u32);
        #[cfg(windows)]
        get_d3d11_device = "cuD3D11GetDevice"(*mut c_int, *mut c_void);
        #[cfg(windows)]
        create_context = "cuCtxCreate_v2"(*mut *mut c_void, u32, c_int);
        #[cfg(windows)]
        destroy_context = "cuCtxDestroy_v2"(*mut c_void);
        push_context = "cuCtxPushCurrent_v2"(*mut c_void);
        pop_context = "cuCtxPopCurrent_v2"(*mut *mut c_void);
        allocate_pitched = "cuMemAllocPitch_v2"(*mut u64, *mut usize, usize, usize, u32);
        free = "cuMemFree_v2"(u64);
        #[cfg(windows)]
        register_d3d11 = "cuGraphicsD3D11RegisterResource"(*mut *mut c_void, *mut c_void, u32);
        unregister_graphics = "cuGraphicsUnregisterResource"(*mut c_void);
        map_graphics = "cuGraphicsMapResources"(u32, *mut *mut c_void, *mut c_void);
        unmap_graphics = "cuGraphicsUnmapResources"(u32, *mut *mut c_void, *mut c_void);
        get_mapped_array =
            "cuGraphicsSubResourceGetMappedArray"(*mut *mut c_void, *mut c_void, u32, u32);
        copy_2d = "cuMemcpy2D_v2"(*const CudaCopy);
        #[cfg(target_os = "linux")]
        synchronize_stream = "cuStreamSynchronize"(*mut c_void);
        #[cfg(target_os = "linux")]
        get_error_name = "cuGetErrorName"(c_int, *mut *const c_char);
        #[cfg(target_os = "linux")]
        get_error_text = "cuGetErrorString"(c_int, *mut *const c_char);
        #[cfg(target_os = "linux")]
        count_devices = "cuDeviceGetCount"(*mut c_int);
        #[cfg(target_os = "linux")]
        get_device = "cuDeviceGet"(*mut c_int, c_int);
        #[cfg(target_os = "linux")]
        get_pci_bus_id = "cuDeviceGetPCIBusId"(*mut c_char, c_int, c_int);
        #[cfg(target_os = "linux")]
        set_primary_context_flags = "cuDevicePrimaryCtxSetFlags"(c_int, u32);
        #[cfg(target_os = "linux")]
        retain_primary_context = "cuDevicePrimaryCtxRetain"(*mut *mut c_void, c_int);
        #[cfg(target_os = "linux")]
        release_primary_context = "cuDevicePrimaryCtxRelease"(c_int);
        #[cfg(target_os = "linux")]
        create_stream = "cuStreamCreate"(*mut *mut c_void, u32);
        #[cfg(target_os = "linux")]
        destroy_stream = "cuStreamDestroy_v2"(*mut c_void);
        #[cfg(target_os = "linux")]
        allocate = "cuMemAlloc_v2"(*mut u64, usize);
        #[cfg(target_os = "linux")]
        copy_from_host = "cuMemcpyHtoD_v2"(u64, *const c_void, usize);
        #[cfg(target_os = "linux")]
        copy_2d_async = "cuMemcpy2DAsync_v2"(*const CudaCopy, *mut c_void);
        #[cfg(target_os = "linux")]
        create_array = "cuArrayCreate_v2"(*mut *mut c_void, *const c_void);
        #[cfg(target_os = "linux")]
        destroy_array = "cuArrayDestroy"(*mut c_void);
        #[cfg(target_os = "linux")]
        create_texture = "cuTexObjectCreate"(*mut u64, *const c_void, *const c_void, *const c_void);
        #[cfg(target_os = "linux")]
        destroy_texture = "cuTexObjectDestroy"(u64);
        #[cfg(target_os = "linux")]
        load_module = "cuModuleLoadData"(*mut *mut c_void, *const c_void);
        #[cfg(target_os = "linux")]
        unload_module = "cuModuleUnload"(*mut c_void);
        #[cfg(target_os = "linux")]
        get_function = "cuModuleGetFunction"(*mut *mut c_void, *mut c_void, *const c_char);
        #[cfg(target_os = "linux")]
        launch_kernel = "cuLaunchKernel"(
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
            *mut c_void,
            *mut *mut c_void,
            *mut *mut c_void
        );
        #[cfg(target_os = "linux")]
        register_gl_image = "cuGraphicsGLRegisterImage"(*mut *mut c_void, u32, u32, u32);
        #[cfg(target_os = "linux")]
        register_gl_buffer = "cuGraphicsGLRegisterBuffer"(*mut *mut c_void, u32, u32);
        #[cfg(target_os = "linux")]
        get_mapped_pointer =
            "cuGraphicsResourceGetMappedPointer_v2"(*mut u64, *mut usize, *mut c_void);
    }
}

#[cfg(all(target_os = "linux", feature = "pyrowave"))]
cuda! {
    /// To share resources with other APIs, which older drivers can't
    CudaExternal {
        get_uuid = "cuDeviceGetUuid"(*mut [u8; 16], c_int);
        import_memory = "cuImportExternalMemory"(*mut *mut c_void, *const c_void);
        get_imported_pointer =
            "cuExternalMemoryGetMappedBuffer"(*mut u64, *mut c_void, *const c_void);
        destroy_imported_memory = "cuDestroyExternalMemory"(*mut c_void);
        import_semaphore = "cuImportExternalSemaphore"(*mut *mut c_void, *const c_void);
        destroy_imported_semaphore = "cuDestroyExternalSemaphore"(*mut c_void);
        wait_for_semaphores =
            "cuWaitExternalSemaphoresAsync"(*const *mut c_void, *const c_void, u32, *mut c_void);
        signal_semaphores =
            "cuSignalExternalSemaphoresAsync"(*const *mut c_void, *const c_void, u32, *mut c_void);
    }
}
