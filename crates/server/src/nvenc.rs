//! The native NVIDIA encoder: NVENC fed with a D3D11 texture or a CUDA buffer the color converter
//! writes into, one frame at a time

use std::ffi::{c_int, c_void};
use std::ptr;
use std::time::Instant;

use log::{debug, error, info, warn};
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
#[cfg(windows)]
use windows::core::Interface as _;

mod config;
#[cfg_attr(windows, path = "nvenc/d3d11.rs")]
#[cfg_attr(not(windows), path = "nvenc/cuda.rs")]
mod input;
mod sdk;

use crate::settings::{self, Nv};
use crate::value_tracker::Tracker;
#[cfg(windows)]
use crate::video::backend::EncodeParams;
use crate::video::backend::HdrMetadata;
use config::{Built, Codec, Plan, Quality, Stream};
use input::Input;
use sdk::{
    APIS, Config, ContentLightLevel, InitializeParams, MasteringDisplay, Nvenc, Session, Status,
};

impl HdrMetadata {
    fn has_light_level(&self) -> bool {
        self.max_content_light_level != 0 || self.max_frame_average_light_level != 0
    }

    fn has_mastering_display(&self) -> bool {
        self.max_display_luminance != 0
    }

    fn create_mastering_display(&self, codec: Codec) -> MasteringDisplay {
        let max = u32::from(self.max_display_luminance);
        let min = u32::from(self.min_display_luminance);
        let is_av1 = codec == Codec::Av1;
        let scale = |point: [u16; 2]| {
            if !is_av1 {
                return point;
            }
            // Casts saturate
            point.map(|value| (f64::from(value) * (65536.0 / 50000.0)).round() as u16)
        };
        let [red, green, blue] = self.primaries.map(scale);
        MasteringDisplay {
            green,
            blue,
            red,
            white: scale(self.white),
            max_luma: max * if is_av1 { 256 } else { 10000 },
            min_luma: if is_av1 {
                (f64::from(min) * (16384.0 / 10000.0)).round() as u32
            } else {
                min
            },
        }
    }
}

fn log_hdr_metadata(metadata: &HdrMetadata) {
    info!(
        "NvEnc: HDR metadata set (mastering peak {} nits, MaxCLL {} nits, MaxFALL {} nits)",
        metadata.max_display_luminance,
        metadata.max_content_light_level,
        metadata.max_frame_average_light_level
    );
}

/// Regions encoded at other quality than the rest
#[cfg(windows)]
struct Regions {
    /// Block size of the map: a macroblock in H.264, a CTB in HEVC
    unit: usize,
    generation: u64,
    map: Vec<i8>,
}

#[cfg(windows)]
impl Regions {
    /// None while no region differs
    fn update(&mut self, width: u32, height: u32) -> Option<&[i8]> {
        let mut cells = Vec::new();
        let generation = crate::desk::get_background_cells(&mut cells);
        if generation == 0 {
            return None;
        }
        if generation != self.generation {
            self.generation = generation;
            let unit = self.unit;
            let columns = (width as usize).div_ceil(unit);
            let rows = (height as usize).div_ceil(unit);
            self.map.clear();
            self.map.resize(columns * rows, 0);
            // A block takes the delta of the region its center is in
            for &[x, y, w, h, delta] in &cells {
                let is_inside = |block: usize, start: i32, size: i32| {
                    let center = (block * unit + unit / 2) as i32;
                    center >= start && center < start + size
                };
                for row in (0..rows).filter(|&row| is_inside(row, y, h)) {
                    for column in (0..columns).filter(|&column| is_inside(column, x, w)) {
                        self.map[row * columns + column] = delta.clamp(-51, 51) as i8;
                    }
                }
            }
        }
        Some(&self.map)
    }
}

/// What's in use only between a successful initialization and the teardown
struct Active {
    codec: Codec,
    width: u32,
    height: u32,
    params: InitializeParams,
    config: Config,
    reference_frames: u32,
    can_invalidate: bool,
    hdr: Option<HdrMetadata>,
    #[cfg(windows)]
    regions: Option<Regions>,

    last_encoded: u64,
    last_invalidated: (u64, u64),
    /// The next frame is the first after an invalidation
    is_after_invalidation: bool,

    frame_size: Tracker,
    frame_qp: Tracker,
    encode_latency: Tracker,
}

/// Why a session can't be used
enum Failure {
    Call(&'static str, Status),
    Reported,
}

pub struct Encoder {
    input: Input,
    nvenc: Option<Nvenc>,
    session: Option<Session>,
    /// Null if the session is synchronous
    event: *mut c_void,
    bitstream: *mut c_void,
    registered: *mut c_void,
    active: Option<Active>,
}

// The driver takes calls from any thread, one at a time
unsafe impl Send for Encoder {}

struct Selected {
    preset: Option<Config>,
    params: InitializeParams,
    can_invalidate: bool,
}

impl Encoder {
    fn new(input: Input) -> Self {
        Self {
            input,
            nvenc: None,
            session: None,
            event: ptr::null_mut(),
            bitstream: ptr::null_mut(),
            registered: ptr::null_mut(),
            active: None,
        }
    }

    #[cfg(windows)]
    pub fn open(device: &ID3D11Device) -> Self {
        Self::new(Input::new(device.clone()))
    }

    /// Creates the session
    #[cfg(windows)]
    pub fn start(&mut self, params: &EncodeParams) -> bool {
        let settings = settings::get().video.nv;
        self.initialize(&Stream::new(params), &settings, params.hdr_metadata)
    }

    /// What a started encoder reads frames from
    #[cfg(windows)]
    pub fn get_texture(&self) -> Option<&ID3D11Texture2D> {
        self.input.get_texture()
    }

    fn initialize(&mut self, stream: &Stream, settings: &Nv, hdr: Option<HdrMetadata>) -> bool {
        let Some(_context) = self.input.enter() else {
            error!("NvEnc: couldn't enter the platform device context while creating the encoder");
            return false;
        };
        let Some(codec) = stream.get_codec() else {
            error!("NvEnc: unknown video format {}", stream.video_format);
            return false;
        };
        if let Some(hdr) = &hdr {
            log_hdr_metadata(hdr);
        }
        #[cfg(windows)]
        let quality = Quality::select(stream, settings);
        #[cfg(not(windows))]
        let quality = Quality::default();
        let plan = Plan {
            stream,
            settings,
            quality,
            codec,
            hdr: hdr.as_ref(),
        };
        if self.create(&plan).is_some() {
            return true;
        }
        self.close();
        false
    }

    /// Whatever it did has to be closed on failure
    fn create(&mut self, plan: &Plan) -> Option<()> {
        self.nvenc = Some(Nvenc::load()?);
        let Selected {
            preset,
            mut params,
            can_invalidate,
        } = self.select_session(plan)?;
        let stream = plan.stream;
        let session = self.session.as_mut()?;
        let engines = plan.get_engine_count(session);
        let mut built = plan.build(session, preset, &mut params, can_invalidate);
        initialize_session(
            session,
            &self.input,
            plan,
            &mut params,
            &mut built,
            preset.is_some(),
        )?;

        if !self.event.is_null() {
            session
                .register_event(self.event)
                .inspect_err(|e| error!("NvEnc: NvEncRegisterAsyncEvent() failed: {e}"))
                .ok()?;
        }
        self.bitstream = session
            .create_bitstream()
            .inspect_err(|e| error!("NvEnc: NvEncCreateBitstreamBuffer() failed: {e}"))
            .ok()?;

        let mut resource = session.api.create_register_resource();
        resource.width = params.width;
        resource.height = params.height;
        resource.format = stream.get_format();
        self.input.create_surface(&mut resource)?;
        self.registered = session
            .register_resource(&mut resource)
            .inspect_err(|e| error!("NvEnc: NvEncRegisterResource() failed: {e}"))
            .ok()?;

        debug!(
            "NvEnc: requested encoded frame size {:.2} kB",
            f64::from(stream.bitrate_kbps) / 8.0 / f64::from(stream.framerate)
        );
        info!(
            "NvEnc: created encoder {} P{} api={}{}",
            plan.codec.get_name(),
            plan.get_preset().0,
            session.api,
            plan.describe(&built, !self.event.is_null(), engines)
        );
        #[cfg(not(windows))]
        self.input.synchronize_with(session);

        self.active = Some(Active {
            codec: plan.codec,
            width: params.width,
            height: params.height,
            params,
            config: built.config,
            reference_frames: built.reference_frames,
            can_invalidate: built.can_invalidate,
            hdr: plan.hdr.copied(),
            #[cfg(windows)]
            regions: plan.has_regions().then(|| Regions {
                unit: if plan.codec == Codec::Hevc { 32 } else { 16 },
                generation: 0,
                map: Vec::new(),
            }),
            last_encoded: 0,
            last_invalidated: (0, 0),
            is_after_invalidation: false,
            frame_size: Tracker::new("NvEnc: encoded frame sizes in kB", ""),
            frame_qp: Tracker::new("NvEnc: frame average QP", ""),
            encode_latency: Tracker::new("NvEnc: native encode call latency", "ms"),
        });
        Some(())
    }

    /// Opens a session of the newest API the driver takes
    fn select_session(&mut self, plan: &Plan) -> Option<Selected> {
        for api in APIS.iter().filter(|api| plan.codec.is_supported_by(api)) {
            let session = match self.nvenc.as_ref()?.create_session(api) {
                Ok(session) => session,
                Err(Status::INVALID_VERSION) => continue,
                Err(_) => return None,
            };
            let (device_type, device) = self.input.open_device(plan.stream.get_format())?;
            self.event = self.input.get_event();
            let session = self.session.insert(session);
            let result = session
                .open(device_type, device)
                .map_err(|e| Failure::Call("NvEncOpenEncodeSessionEx()", e))
                .and_then(|()| check_session(session, plan, &mut self.event));
            match result {
                Ok(selected) => return Some(selected),
                Err(Failure::Call(call, Status::INVALID_VERSION)) => {
                    debug!("NvEnc: {call} rejected API {api}");
                    session
                        .destroy()
                        .inspect_err(|e| {
                            error!("NvEnc: couldn't destroy the rejected API session: {e}");
                        })
                        .ok()?;
                    self.session = None;
                }
                Err(Failure::Call(call, e)) => {
                    error!("NvEnc: {call} failed for API {api}: {e}");
                    return None;
                }
                Err(Failure::Reported) => return None,
            }
        }
        error!(
            "NvEnc: no compatible driver API found for {}",
            plan.codec.get_name()
        );
        None
    }

    /// False if the driver may still use the session's resources
    fn close(&mut self) -> bool {
        let Some(session) = self.session.as_mut().filter(|session| session.is_open()) else {
            return true;
        };
        let Some(_context) = self.input.enter() else {
            error!(
                "NvEnc: couldn't enter the platform device context while destroying the encoder"
            );
            return false;
        };
        self.active = None;
        if !self.bitstream.is_null() {
            if let Err(e) = session.destroy_bitstream(self.bitstream) {
                error!("NvEnc: NvEncDestroyBitstreamBuffer() failed: {e}");
            }
            self.bitstream = ptr::null_mut();
        }
        if !self.event.is_null()
            && let Err(e) = session.unregister_event(self.event)
        {
            error!("NvEnc: NvEncUnregisterAsyncEvent() failed: {e}");
        }
        if !self.registered.is_null() {
            if let Err(e) = session.unregister_resource(self.registered) {
                error!("NvEnc: NvEncUnregisterResource() failed: {e}");
            }
            self.registered = ptr::null_mut();
        }
        if let Err(e) = session.destroy() {
            error!("NvEnc: NvEncDestroyEncoder() failed: {e}");
            #[cfg(windows)]
            self.abandon_session();
            return false;
        }
        self.session = None;
        true
    }

    /// The library can't be unloaded while it has a session
    fn abandon_session(&mut self) {
        self.session = None;
        std::mem::forget(self.nvenc.take());
    }

    pub fn encode(
        &mut self,
        frame: u64,
        force_idr: bool,
        write: impl FnOnce(&[u8], u64, bool, bool),
    ) {
        let started = Instant::now();
        self.encode_picture(frame, force_idr, write);
        if let Some(active) = &mut self.active {
            active
                .encode_latency
                .collect(started.elapsed().as_secs_f64() * 1000.0);
        }
    }

    fn encode_picture(
        &mut self,
        frame: u64,
        force_idr: bool,
        write: impl FnOnce(&[u8], u64, bool, bool),
    ) -> Option<()> {
        let Some(_context) = self.input.enter() else {
            error!("NvEnc: couldn't enter the platform device context while encoding");
            return None;
        };
        let active = self.active.as_mut()?;
        let session = self.session.as_ref()?;
        if !self.input.synchronize() {
            error!("NvEnc: failed to synchronize input buffer");
            return None;
        }

        let mapped = session
            .map_input(self.registered)
            .inspect_err(|e| error!("NvEnc: NvEncMapInputResource() failed: {e}"))
            .ok()?;
        let mut picture = session.api.create_picture();
        picture.width = active.width;
        picture.height = active.height;
        picture.flags = if force_idr { sdk::PICTURE_FORCE_IDR } else { 0 };
        picture.timestamp = frame;
        picture.structure = sdk::PICTURE_STRUCT_FRAME;
        picture.input = mapped.resource;
        picture.format = mapped.format;
        picture.bitstream = self.bitstream;
        picture.event = self.event;

        let light_level;
        let mastering_display;
        if let Some(hdr) = active
            .hdr
            .filter(|_| active.codec != Codec::H264 && config::has_hdr_metadata(session.api))
        {
            let is_av1 = active.codec == Codec::Av1;
            if hdr.has_light_level() {
                light_level = ContentLightLevel {
                    max_content: hdr.max_content_light_level,
                    max_frame_average: hdr.max_frame_average_light_level,
                };
                if is_av1 {
                    picture.set_av1_light_level(&light_level);
                } else {
                    picture.set_hevc_light_level(&light_level);
                }
            }
            if hdr.has_mastering_display() {
                mastering_display = hdr.create_mastering_display(active.codec);
                if is_av1 {
                    picture.set_av1_mastering_display(&mastering_display);
                } else {
                    picture.set_hevc_mastering_display(&mastering_display);
                }
            }
        }
        #[cfg(windows)]
        if let Some(regions) = &mut active.regions
            && let Some(map) = regions.update(active.width, active.height)
        {
            picture.set_qp_map(session.api, map);
        }

        let result = session
            .encode(&mut picture)
            .inspect_err(|e| error!("NvEnc: NvEncEncodePicture() failed: {e}"))
            .ok()
            .and_then(|()| {
                if !self.event.is_null() && !self.input.wait_for_event(100) {
                    error!("NvEnc: frame {frame} encode completion wait unsuccessful");
                    return None;
                }
                session
                    .lock_bitstream(self.bitstream, self.event.is_null())
                    .inspect_err(|e| error!("NvEnc: NvEncLockBitstream() failed: {e}"))
                    .ok()
            })
            .map(|locked| {
                let is_idr = locked.picture_type == sdk::PICTURE_TYPE_IDR;
                write(
                    locked.get_data(),
                    locked.timestamp,
                    is_idr,
                    active.is_after_invalidation,
                );
                active.is_after_invalidation = false;
                active.last_encoded = frame;
                if is_idr {
                    debug!("NvEnc: idr frame {}", locked.timestamp);
                }
                // The picture quality the bits bought: lower is better
                active.frame_qp.collect(locked.average_qp.into());
                active
                    .frame_size
                    .collect(locked.get_data().len() as f64 / 1000.0);
                if let Err(e) = session.unlock_bitstream(self.bitstream) {
                    error!("NvEnc: NvEncUnlockBitstream() failed: {e}");
                }
            });
        if let Err(e) = session.unmap_input(mapped.resource) {
            error!("NvEnc: NvEncUnmapInputResource() failed: {e}");
        }
        result
    }

    /// If false, the next frame must be an IDR
    pub fn invalidate(&mut self, first: u64, last: u64) -> bool {
        let Some(_context) = self.input.enter() else {
            return false;
        };
        let (Some(active), Some(session)) = (&mut self.active, &self.session) else {
            return false;
        };
        if !active.can_invalidate {
            return false;
        }
        let (done_first, done_last) = active.last_invalidated;
        if first >= done_first && last <= done_last {
            debug!("NvEnc: rfi request {first}-{last} already done");
            return true;
        }
        active.is_after_invalidation = true;
        if last < first {
            error!("NvEnc: invalid rfi request {first}-{last}, generating IDR");
            return false;
        }
        debug!(
            "NvEnc: rfi request {first}-{last} expanding to last encoded frame {}",
            active.last_encoded
        );
        let last = active.last_encoded;
        active.last_invalidated = (first, last);
        // Wraps for frames that weren't encoded yet
        if last.wrapping_sub(first).wrapping_add(1) >= active.reference_frames.into() {
            debug!("NvEnc: rfi request too large, generating IDR");
            return false;
        }
        (first..=last).all(|frame| {
            session
                .invalidate_reference(frame)
                .inspect_err(|e| error!("NvEnc: NvEncInvalidateRefFrames() {frame} failed: {e}"))
                .is_ok()
        })
    }

    /// If false, the encoder has to be made anew
    pub fn set_hdr_metadata(&mut self, hdr: HdrMetadata) {
        log_hdr_metadata(&hdr);
        if let Some(active) = &mut self.active {
            active.hdr = Some(hdr);
        }
    }

    pub fn set_bitrate(&mut self, bitrate_kbps: c_int) -> bool {
        let Some(_context) = self.input.enter() else {
            return false;
        };
        let (Some(active), Some(session)) = (&mut self.active, &self.session) else {
            warn!("NvEnc: encoder not initialized; cannot change bitrate");
            return false;
        };
        if !(1..=800_000).contains(&bitrate_kbps) {
            error!("NvEnc: out-of-range bitrate {bitrate_kbps} kbps");
            return false;
        }
        let bitrate = bitrate_kbps as u32 * 1000;
        let previous = active.config.rate_control.average_bitrate;

        let mut config = active.config;
        let rate = &mut config.rate_control;
        rate.average_bitrate = bitrate;
        rate.max_bitrate = bitrate;
        // Scale the VBV buffer with the bitrate so the rate controller keeps a comparable buffering
        // window, with a floor to avoid an undersized buffer.
        if rate.vbv_buffer_size > 0 && previous > 0 {
            let scaled = u64::from(bitrate) * u64::from(rate.vbv_buffer_size) / u64::from(previous);
            rate.vbv_buffer_size = scaled.max(100_000).try_into().unwrap_or(u32::MAX);
        }
        // When raising the ceiling, reset the rate controller and force an IDR so the higher bitrate
        // takes effect immediately instead of draining the old VBV first.
        if let Err(e) = session.reconfigure(&active.params, &mut config, bitrate > previous) {
            error!("NvEnc: nvEncReconfigureEncoder() for {bitrate_kbps} kbps failed: {e}");
            return false;
        }
        active.config = config;
        info!(
            "NvEnc: {} bitrate reconfigured to {bitrate_kbps} kbps",
            active.codec.get_name()
        );
        true
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.close() {
            error!("NvEnc: leaving the native library loaded, the encoder couldn't be destroyed");
            self.abandon_session();
            #[cfg(not(windows))]
            self.input.abandon_buffer();
        }
    }
}

/// Whether an open session can encode the stream
fn check_session(
    session: &Session,
    plan: &Plan,
    event: &mut *mut c_void,
) -> Result<Selected, Failure> {
    let (stream, codec) = (plan.stream, plan.codec.get_guid());
    let has_codec = session
        .has_codec(codec)
        .map_err(|e| Failure::Call("NvEncGetEncodeGUIDs()", e))?;
    if !has_codec {
        error!("NvEnc: encoding format is not supported by the gpu");
        return Err(Failure::Reported);
    }
    let get = |capability, call| {
        session
            .get_capability(codec, capability)
            .map_err(|e| Failure::Call(call, e))
    };
    let max_width = get(sdk::CAPS_WIDTH_MAX, "NvEncGetEncodeCaps(width)")?;
    let max_height = get(sdk::CAPS_HEIGHT_MAX, "NvEncGetEncodeCaps(height)")?;
    if stream.width > max_width || stream.height > max_height {
        error!(
            "NvEnc: gpu max encode resolution {max_width}x{max_height}, requested {}x{}",
            stream.width, stream.height
        );
        return Err(Failure::Reported);
    }
    if stream.ten_bit && get(sdk::CAPS_10BIT, "NvEncGetEncodeCaps(10-bit)")? == 0 {
        error!("NvEnc: gpu doesn't support 10-bit encode");
        return Err(Failure::Reported);
    }
    if stream.yuv444 && get(sdk::CAPS_YUV444, "NvEncGetEncodeCaps(YUV444)")? == 0 {
        error!("NvEnc: gpu doesn't support YUV444 encode");
        return Err(Failure::Reported);
    }
    #[cfg(windows)]
    if !event.is_null() && get(sdk::CAPS_ASYNC_ENCODE, "NvEncGetEncodeCaps(async)")? == 0 {
        warn!("NvEnc: gpu doesn't support async encode");
        *event = ptr::null_mut();
    }
    let can_invalidate = get(sdk::CAPS_REFERENCE_INVALIDATION, "NvEncGetEncodeCaps(rfi)")? != 0;
    Ok(Selected {
        preset: get_preset_config(session, plan)?,
        params: plan.create_params(session.api, !event.is_null()),
        can_invalidate,
    })
}

/// None if the driver can't give it, but may still take the preset
fn get_preset_config(session: &Session, plan: &Plan) -> Result<Option<Config>, Failure> {
    let (api, codec, preset) = (session.api, plan.codec.get_guid(), plan.get_preset().1);
    debug!("NvEnc: querying preset config for API {api}");
    let mut error =
        match session.get_preset_config(codec, preset, Some(sdk::TUNING_ULTRA_LOW_LATENCY)) {
            Ok(config) => return Ok(Some(config)),
            Err(e) => e,
        };
    debug!("NvEnc: NvEncGetEncodePresetConfigEx() returned {error} for API {api}");
    if config::is_rejection(error) && plan.codec != Codec::Av1 {
        error = match session.get_preset_config(codec, preset, None) {
            Ok(config) => {
                debug!("NvEnc: falling back to NvEncGetEncodePresetConfig() for API {api}");
                return Ok(Some(config));
            }
            Err(e) => e,
        };
        debug!("NvEnc: NvEncGetEncodePresetConfig() returned {error} for API {api}");
    }
    if !config::is_rejection(error) {
        error!("NvEnc: couldn't get the preset config: {error}");
        return Err(Failure::Reported);
    }
    warn!(
        "NvEnc: preset config queries were rejected for API {api}; will initialize with presetGUID + tuningInfo defaults"
    );
    Ok(None)
}

fn initialize_session(
    session: &mut Session,
    input: &Input,
    plan: &Plan,
    params: &mut InitializeParams,
    built: &mut Built,
    has_preset: bool,
) -> Option<()> {
    let Err(error) = session.initialize(params, Some(&mut built.config)) else {
        return Some(());
    };
    if let Some(detail) = session.get_last_error() {
        error!("NvEnc: driver error detail: {detail}");
    }
    if has_preset || error != Status::INVALID_PARAM {
        error!("NvEnc: NvEncInitializeEncoder() failed: {error}");
        return None;
    }
    if plan.needs_hdr_config(session.api) {
        error!(
            "NvEnc: NvEncInitializeEncoder() failed: {error} (driver-default retry disabled because it would drop HDR10 metadata)"
        );
        return None;
    }
    if plan.codec == Codec::Av1 {
        error!(
            "NvEnc: NvEncInitializeEncoder() failed: {error} (AV1 preset fallback unavailable; skipping driver-default retry)"
        );
        return None;
    }

    // Without the preset's config, ours may have missed required fields. The driver initializes a
    // session only once.
    debug!(
        "NvEnc: explicit config rejected ({error}); retrying NvEncInitializeEncoder() with driver defaults"
    );
    session
        .destroy()
        .inspect_err(|e| {
            error!("NvEnc: couldn't destroy the rejected explicit-config session: {e}");
        })
        .ok()?;
    let (device_type, device) = input.get_device();
    session
        .open(device_type, device)
        .and_then(|()| session.initialize(params, None))
        .inspect_err(|e| {
            error!(
                "NvEnc: NvEncInitializeEncoder() failed with both explicit config ({error}) and driver defaults ({e})"
            );
        })
        .ok()?;
    info!("NvEnc: initialized with driver defaults (preset config was unavailable)");
    Some(())
}

type WriteFrame = unsafe extern "C" fn(
    context: *mut c_void,
    data: *const u8,
    length: usize,
    index: u64,
    idr: bool,
    after_rfi: bool,
);

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_new(device: *mut c_void) -> *mut Encoder {
    let device = unsafe { ID3D11Device::from_raw_borrowed(&device) }.expect("null device");
    Box::into_raw(Box::new(Encoder::open(device)))
}

/// The context and the stream must outlive the encoder
#[cfg(not(windows))]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_new(context: *mut c_void, stream: *mut c_void) -> *mut Encoder {
    Box::into_raw(Box::new(Encoder::new(Input::new(context, stream))))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_initialize(
    encoder: *mut Encoder,
    stream: *const Stream,
    hdr: *const HdrMetadata,
) -> bool {
    let settings = settings::get().video.nv;
    unsafe { (*encoder).initialize(&*stream, &settings, hdr.as_ref().copied()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_free(encoder: *mut Encoder) {
    drop(unsafe { Box::from_raw(encoder) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_encode(
    encoder: *mut Encoder,
    frame: u64,
    force_idr: bool,
    context: *mut c_void,
    write: WriteFrame,
) {
    unsafe { &mut *encoder }.encode(frame, force_idr, |data, index, idr, after_rfi| unsafe {
        write(context, data.as_ptr(), data.len(), index, idr, after_rfi);
    });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_invalidate(encoder: *mut Encoder, first: u64, last: u64) -> bool {
    unsafe { &mut *encoder }.invalidate(first, last)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_set_bitrate(encoder: *mut Encoder, bitrate_kbps: c_int) -> bool {
    unsafe { &mut *encoder }.set_bitrate(bitrate_kbps)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_set_hdr_metadata(encoder: *mut Encoder, hdr: *const HdrMetadata) {
    unsafe { (*encoder).set_hdr_metadata(*hdr) };
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_get_input_texture(encoder: *mut Encoder) -> *mut c_void {
    unsafe { &*encoder }
        .get_texture()
        .map_or(ptr::null_mut(), |texture| texture.as_raw())
}

#[cfg(not(windows))]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_get_input_buffer(encoder: *mut Encoder, pitch: *mut usize) -> u64 {
    let (buffer, buffer_pitch) = unsafe { &*encoder }.input.get_buffer();
    unsafe { pitch.write(buffer_pitch) };
    buffer
}

/// False if the driver may still use the encoder's CUDA resources
#[cfg(not(windows))]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_nvenc_close(encoder: *mut Encoder) -> bool {
    let encoder = unsafe { &mut *encoder };
    encoder.input.finish_conversion() && encoder.close()
}
