//! Encoder inputs in the memory of VA-API

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Arc;

use log::{error, info, warn};

use super::egl::{Context, Display};
use super::gl::{Loader, Scaler, Target};
use super::{ConverterParams, get_components, prepare_frame};
use crate::linux_capture::{Plane, Surface};
use crate::settings;
use crate::video::backend::{AvcodecConverter, Converted, Converter, Image};
use crate::video::ffmpeg::linux::AVVAAPIDeviceContext;
use crate::video::ffmpeg::{self, sys};

type VaDisplay = *mut c_void;
type Profile = c_int;
type Entrypoint = c_int;
type MessageCallback = unsafe extern "C" fn(context: *mut c_void, message: *const c_char);

const PROFILE_H264_MAIN: Profile = 6;
const PROFILE_HEVC_MAIN: Profile = 17;
const PROFILE_HEVC_MAIN_10: Profile = 18;

const ENTRYPOINT_SLICE: Entrypoint = 6;
const ENTRYPOINT_SLICE_LOW_POWER: Entrypoint = 8;

/// VADRMPRIMESurfaceDescriptor
#[repr(C)]
struct SurfaceDescriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    object_count: u32,
    objects: [Object; 4],
    layer_count: u32,
    layers: [Layer; 4],
}

#[repr(C)]
struct Object {
    fd: c_int,
    size: u32,
    modifier: u64,
}

#[repr(C)]
struct Layer {
    format: u32,
    plane_count: u32,
    object_indices: [u32; 4],
    offsets: [u32; 4],
    pitches: [u32; 4],
}

#[repr(C)]
struct ConfigAttribute {
    kind: c_int,
    value: c_uint,
}

unsafe extern "C" {
    fn vaGetDisplayDRM(fd: c_int) -> VaDisplay;
    fn vaInitialize(display: VaDisplay, major: *mut c_int, minor: *mut c_int) -> c_int;
    fn vaTerminate(display: VaDisplay) -> c_int;
    fn vaErrorStr(status: c_int) -> *const c_char;
    fn vaQueryVendorString(display: VaDisplay) -> *const c_char;
    fn vaSetErrorCallback(
        display: VaDisplay,
        callback: MessageCallback,
        context: *mut c_void,
    ) -> Option<MessageCallback>;
    fn vaSetInfoCallback(
        display: VaDisplay,
        callback: MessageCallback,
        context: *mut c_void,
    ) -> Option<MessageCallback>;
    fn vaMaxNumProfiles(display: VaDisplay) -> c_int;
    fn vaMaxNumEntrypoints(display: VaDisplay) -> c_int;
    fn vaQueryConfigProfiles(
        display: VaDisplay,
        profiles: *mut Profile,
        count: *mut c_int,
    ) -> c_int;
    fn vaQueryConfigEntrypoints(
        display: VaDisplay,
        profile: Profile,
        entrypoints: *mut Entrypoint,
        count: *mut c_int,
    ) -> c_int;
    fn vaGetConfigAttributes(
        display: VaDisplay,
        profile: Profile,
        entrypoint: Entrypoint,
        attributes: *mut ConfigAttribute,
        count: c_int,
    ) -> c_int;
    fn vaExportSurfaceHandle(
        display: VaDisplay,
        surface: c_uint,
        kind: u32,
        flags: u32,
        descriptor: *mut c_void,
    ) -> c_int;
}

unsafe fn to_string(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

fn describe_status(status: c_int) -> String {
    unsafe { to_string(vaErrorStr(status)) }
}

/// An initialized display, with the descriptor it uses
struct Connection {
    display: VaDisplay,
    _node: OwnedFd,
}

impl Connection {
    fn open(node: OwnedFd, logs_messages: bool) -> Option<Self> {
        let display = unsafe { vaGetDisplayDRM(node.as_raw_fd()) };
        if display.is_null() {
            let path = std::fs::read_link(format!("/proc/self/fd/{}", node.as_raw_fd()));
            error!(
                "Couldn't open a va display from DRM with device: {}",
                path.unwrap_or_default().display()
            );
            return None;
        }
        let connection = Self {
            display,
            _node: node,
        };
        if logs_messages {
            unsafe {
                vaSetErrorCallback(display, log_error, ptr::null_mut());
                vaSetInfoCallback(display, log_info, ptr::null_mut());
            }
        }
        let (mut major, mut minor) = (0, 0);
        let status = unsafe { vaInitialize(display, &mut major, &mut minor) };
        if status != 0 {
            error!(
                "Couldn't initialize va display: {}",
                describe_status(status)
            );
            return None;
        }
        Some(connection)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { vaTerminate(self.display) };
    }
}

unsafe extern "C" fn log_error(_: *mut c_void, message: *const c_char) {
    error!("{}", unsafe { to_string(message) }.trim_end());
}

unsafe extern "C" fn log_info(_: *mut c_void, message: *const c_char) {
    info!("{}", unsafe { to_string(message) }.trim_end());
}

fn query_entrypoints(display: VaDisplay, profile: Profile) -> Option<Vec<Entrypoint>> {
    let mut entrypoints = vec![0; unsafe { vaMaxNumEntrypoints(display) }.max(0) as usize];
    let mut count = 0;
    let status =
        unsafe { vaQueryConfigEntrypoints(display, profile, entrypoints.as_mut_ptr(), &mut count) };
    if status != 0 {
        error!("Couldn't query entrypoints: {}", describe_status(status));
        return None;
    }
    entrypoints.truncate(count.max(0) as usize);
    Some(entrypoints)
}

fn is_profile_supported(display: VaDisplay, profile: Profile) -> bool {
    let mut profiles = vec![0; unsafe { vaMaxNumProfiles(display) }.max(0) as usize];
    let mut count = 0;
    let status = unsafe { vaQueryConfigProfiles(display, profiles.as_mut_ptr(), &mut count) };
    if status != 0 {
        error!("Failed to query VA profiles: {}", describe_status(status));
        return false;
    }
    profiles.truncate(count.max(0) as usize);
    profiles.contains(&profile)
}

/// None if the driver doesn't know the attribute
fn get_attribute(
    display: VaDisplay,
    profile: Profile,
    entrypoint: Entrypoint,
    kind: c_int,
) -> Option<u32> {
    let mut attribute = ConfigAttribute { kind, value: 0 };
    let status = unsafe { vaGetConfigAttributes(display, profile, entrypoint, &mut attribute, 1) };
    (status == 0).then_some(attribute.value)
}

/// Whether the GPU encodes H.264, and HEVC in the mode clients are told
pub fn can_encode(node: BorrowedFd, hevc_mode: i32) -> bool {
    let Some(connection) =
        (node.try_clone_to_owned().ok()).and_then(|node| Connection::open(node, false))
    else {
        return false;
    };
    let can_encode = |profile| {
        query_entrypoints(connection.display, profile).is_some_and(|entrypoints| {
            entrypoints.contains(&ENTRYPOINT_SLICE)
                || entrypoints.contains(&ENTRYPOINT_SLICE_LOW_POWER)
        })
    };
    can_encode(PROFILE_H264_MAIN)
        && (hevc_mode <= 1 || can_encode(PROFILE_HEVC_MAIN))
        && (hevc_mode <= 2 || can_encode(PROFILE_HEVC_MAIN_10))
}

fn get_profile(context: &sys::AVCodecContext) -> Option<Profile> {
    let profile = match (context.codec_id, context.profile) {
        // VA-API has none for 4:4:4
        (sys::AV_CODEC_ID_H264, _) => Some(7),
        (sys::AV_CODEC_ID_HEVC, sys::AV_PROFILE_HEVC_REXT) => {
            match get_components(context.sw_pix_fmt).map(|components| components.depth) {
                Some(10) => Some(27),
                Some(8) => Some(26),
                _ => None,
            }
        }
        (sys::AV_CODEC_ID_HEVC, sys::AV_PROFILE_HEVC_MAIN_10) => Some(PROFILE_HEVC_MAIN_10),
        (sys::AV_CODEC_ID_HEVC, sys::AV_PROFILE_HEVC_MAIN) => Some(PROFILE_HEVC_MAIN),
        (sys::AV_CODEC_ID_AV1, sys::AV_PROFILE_AV1_HIGH) => Some(33),
        (sys::AV_CODEC_ID_AV1, sys::AV_PROFILE_AV1_MAIN) => Some(32),
        _ => None,
    };
    if profile.is_none() {
        error!("Unknown encoder profile: {}", context.profile);
    }
    profile
}

pub struct VaapiConverter {
    params: ConverterParams,
    node: File,
    loader: Loader,
    graphics: Option<(Scaler, Target)>,
    // Both need the GPU driver, which can be gone with the context
    frame: Option<ffmpeg::Frame>,
    device: Option<(VaDisplay, ffmpeg::Buffer)>,
    context: Option<Arc<Context>>,
}

unsafe impl Send for VaapiConverter {}

impl VaapiConverter {
    pub fn new(params: ConverterParams, node: File) -> Self {
        Self {
            loader: Loader::new(params.offset),
            params,
            node,
            graphics: None,
            frame: None,
            context: None,
            device: None,
        }
    }
}

impl Drop for VaapiConverter {
    fn drop(&mut self) {
        let _current = self.context.as_ref().and_then(|context| context.enter());
        self.loader.clear();
    }
}

impl Converter for VaapiConverter {
    fn convert(&mut self, image: &dyn Image) -> Option<Converted> {
        let context = self.context.as_ref()?;
        let (scaler, target) = self.graphics.as_mut()?;
        let _current = context.enter()?;
        self.loader.load(context, scaler, image)?;
        scaler.convert(target);
        Some(Converted::default())
    }
}

impl AvcodecConverter for VaapiConverter {
    fn initialize(&mut self) -> bool {
        self.context = (self.node.try_clone().ok())
            .and_then(|node| Display::open_gbm(node.into()))
            .and_then(|display| Context::new(&display))
            .map(Arc::new);
        self.context.is_some()
    }

    fn create_device_context(
        &mut self,
        _derived: Option<sys::AVHWDeviceType>,
    ) -> Option<ffmpeg::Buffer> {
        unsafe extern "C" fn free(context: *mut sys::AVHWDeviceContext) {
            drop(unsafe { Box::from_raw((*context).user_opaque.cast::<Connection>()) });
        }

        let connection = Connection::open(self.node.try_clone().ok()?.into(), true)?;
        let display = connection.display;
        info!("vaapi vendor: {}", unsafe {
            to_string(vaQueryVendorString(display))
        });
        unsafe {
            let buffer =
                ffmpeg::Buffer::from_raw(sys::av_hwdevice_ctx_alloc(sys::AV_HWDEVICE_TYPE_VAAPI))?;
            let context = &mut *(*buffer.as_ptr()).data.cast::<sys::AVHWDeviceContext>();
            (*context.hwctx.cast::<AVVAAPIDeviceContext>()).display = display;
            context.user_opaque = Box::into_raw(Box::new(connection)).cast();
            context.free = Some(free);
            let result = sys::av_hwdevice_ctx_init(buffer.as_ptr());
            if result != 0 {
                error!(
                    "Failed to create FFMpeg hardware device context: {}",
                    ffmpeg::describe_error(result)
                );
                return None;
            }
            self.device = Some((display, ffmpeg::Buffer::reference(buffer.as_ptr())?));
            Some(buffer)
        }
    }

    fn init_codec_options(
        &mut self,
        context: &mut sys::AVCodecContext,
        options: &mut *mut sys::AVDictionary,
    ) {
        const RATE_CONTROL: c_int = 5;
        const MAX_SLICES: c_int = 14;
        const RC_CBR: u32 = 2;
        const RC_VBR: u32 = 4;
        const ENTRYPOINT_PICTURE: Entrypoint = 7;

        let Some((display, _)) = self.device else {
            return;
        };
        let Some(profile) =
            get_profile(context).filter(|profile| is_profile_supported(display, *profile))
        else {
            return;
        };
        let entrypoints = query_entrypoints(display, profile).unwrap_or_default();
        let preferred = [
            ENTRYPOINT_SLICE_LOW_POWER,
            ENTRYPOINT_SLICE,
            ENTRYPOINT_PICTURE,
        ];
        // The GPU may only decode this profile
        let Some(entrypoint) =
            (preferred.into_iter()).find(|entrypoint| entrypoints.contains(entrypoint))
        else {
            return;
        };

        let mut set = |name: &CStr, value: &CStr| {
            unsafe { sys::av_dict_set(options, name.as_ptr(), value.as_ptr(), 0) };
        };
        if entrypoint == ENTRYPOINT_SLICE_LOW_POWER {
            info!("Using LP encoding mode");
            set(c"low_power", c"1");
        } else {
            info!("Using normal encoding mode");
        }

        let rate_control =
            get_attribute(display, profile, entrypoint, RATE_CONTROL).unwrap_or_default();
        let max_slices = get_attribute(display, profile, entrypoint, MAX_SLICES).unwrap_or(1);
        if i64::from(context.slices) > i64::from(max_slices) {
            info!("Limiting slice count to encoder maximum: {max_slices}");
            context.slices = max_slices as c_int;
        }

        let video = settings::get().video;
        let mut set_qp = || {
            set(
                c"qp",
                &CString::new(video.qp.to_string()).unwrap_or_default(),
            );
        };
        let is_intel = unsafe { to_string(vaQueryVendorString(display)) }.contains("Intel");
        // Use VBR with a single frame VBV when the user forces it and for known good cases:
        // - Intel GPUs
        // - AV1
        //
        // VBR ensures the bitstream isn't full of filler data for bitrate undershoots and
        // single frame VBV ensures that we don't have large bitrate overshoots (at least
        // as much as they can be avoided without pre-analysis).
        //
        // When we have to resort to the default 1 second VBV for encoding quality reasons,
        // we stick to CBR in order to avoid encoding huge frames after bitrate undershoots
        // leave headroom available in the RC window.
        if video.vaapi.strict_rc_buffer || is_intel || context.codec_id == sys::AV_CODEC_ID_AV1 {
            let sys::AVRational { num, den } = context.framerate;
            context.rc_buffer_size =
                (context.bit_rate * i64::from(den) / i64::from(num.max(1))) as c_int;
            if rate_control & RC_VBR != 0 {
                info!("Using VBR with single frame VBV size");
                set(c"rc_mode", c"VBR");
            } else if rate_control & RC_CBR != 0 {
                info!("Using CBR with single frame VBV size");
                set(c"rc_mode", c"CBR");
            } else {
                warn!("Using CQP with single frame VBV size");
                set_qp();
            }
        } else if rate_control & (RC_CBR | RC_VBR) == 0 {
            warn!("Using CQP rate control");
            set_qp();
        } else {
            info!("Using default rate control");
        }
    }

    fn set_frame(&mut self, frame: ffmpeg::Frame, frames: Option<&ffmpeg::Buffer>) -> bool {
        let Some((frame, format)) = prepare_frame(frame, frames) else {
            return false;
        };
        let frame = self.frame.insert(frame);
        let graphics = (self.context.as_ref()).zip(self.device.as_ref()).and_then(
            |(context, (display, _))| {
                let _current = context.enter()?;
                let planes = export_planes(*display, frame.data[3] as usize as c_uint)?;
                let target = Target::import(context, &planes)?;
                let size = (frame.width, frame.height);
                let depth = get_components(format)?.depth;
                let scaler = self.params.create_scaler(context, size, depth)?;
                Some((scaler, target))
            },
        );
        self.graphics = graphics;
        self.graphics.is_some()
    }

    fn get_frame(&mut self) -> &mut sys::AVFrame {
        self.frame.as_mut().expect("set before")
    }
}

fn export_planes(display: VaDisplay, surface: c_uint) -> Option<[Surface; 2]> {
    const DRM_PRIME_2: u32 = 0x4000_0000;
    const WRITE_ONLY: u32 = 2;
    const SEPARATE_LAYERS: u32 = 4;

    let mut descriptor = MaybeUninit::<SurfaceDescriptor>::zeroed();
    let status = unsafe {
        vaExportSurfaceHandle(
            display,
            surface,
            DRM_PRIME_2,
            WRITE_ONLY | SEPARATE_LAYERS,
            descriptor.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        error!(
            "Couldn't export va surface handle: [{surface}]: {}",
            describe_status(status)
        );
        return None;
    }
    let descriptor = unsafe { descriptor.assume_init() };
    let objects: Vec<(OwnedFd, u64)> = (descriptor.objects.iter())
        .take(descriptor.object_count as usize)
        .map(|object| (unsafe { OwnedFd::from_raw_fd(object.fd) }, object.modifier))
        .collect();
    if descriptor.layer_count != 2 {
        error!(
            "Invalid layer count for VA surface: expected 2, got {}",
            descriptor.layer_count
        );
        return None;
    }
    let get_plane = |id: usize| {
        let layer = &descriptor.layers[id];
        let mut surface = Surface {
            // The one with the colors has half the size
            width: descriptor.width >> id,
            height: descriptor.height >> id,
            fourcc: layer.format,
            modifier: objects.get(layer.object_indices[0] as usize)?.1,
            ..Surface::default()
        };
        for plane in 0..(layer.plane_count as usize).min(4) {
            let (fd, _) = objects.get(layer.object_indices[plane] as usize)?;
            surface.planes[plane] = Plane {
                fd: Some(fd.try_clone().ok()?),
                pitch: layer.pitches[plane],
                offset: layer.offsets[plane],
            };
        }
        Some(surface)
    };
    Some([get_plane(0)?, get_plane(1)?])
}
