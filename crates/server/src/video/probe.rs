//! Finds the encoder that works and what it can do, and remembers it for its GPU

use std::ffi::{c_int, c_void};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};
use parking_lot::Mutex;

#[cfg(windows)]
use super::amd;
use super::backend::{AdapterId, Display, StreamConfig, VideoFormat};
use super::client::PacketData;
use super::encoder::{self, Capabilities, Encoder};
use super::ffmpeg::sys;
use super::request::{Request, Source};
use super::session::{self, Error, Session, SessionInput};
use super::{cbs, cpp};
use crate::WriteBytes;
#[cfg(windows)]
use crate::dhclient;
use crate::settings::{self, OptionalInt};
#[cfg(windows)]
use crate::win_capture::{
    self,
    adapter::{self, Adapter},
};

/// What clients are told. The modes of HEVC and AV1 are 1 for unsupported, 2 for 8 bits and 3 for
/// HDR too, that of PyroWave is 1 or 2, and 0 stands for unknown.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Modes {
    pub hevc: c_int,
    pub av1: c_int,
    pub pyrowave: c_int,
    /// Of H.264, HEVC and AV1, with 8 and with 10 bits
    pub has_yuv444: [[bool; 2]; 3],
    pub can_invalidate_references: bool,
}

/// Of the last successful probe, whatever GPU that was for. HEVC and AV1 are what the settings
/// allow while a probe runs.
static MODES: Mutex<Modes> = Mutex::new(Modes {
    hevc: 0,
    av1: 0,
    pyrowave: 0,
    has_yuv444: [[false; 2]; 3],
    can_invalidate_references: false,
});

pub fn get_modes() -> Modes {
    *MODES.lock()
}

/// The settings a result is for, and the GPU. Not the output, which doesn't change what the GPU
/// can do.
#[derive(Clone)]
struct Key {
    settings: String,
    adapter: String,
    /// How the GPU was found
    origin: String,
    is_resolved: bool,
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.settings == other.settings && self.adapter == other.adapter
    }
}

struct Success {
    key: Key,
    has_hdr: bool,
    hevc: Capabilities,
    av1: Capabilities,
    modes: Modes,
}

#[derive(Default)]
struct Cache {
    success: Option<Success>,
    attempted: Option<Key>,
    /// The last failed one and how often it failed
    failure: Option<(Key, u32)>,
    #[cfg(windows)]
    hint: Option<Hint>,
    #[cfg(windows)]
    last_lease: u64,
    /// When a failed probe was last tried again for a client that asked
    retried_at: Option<Instant>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    success: None,
    attempted: None,
    failure: None,
    #[cfg(windows)]
    hint: None,
    #[cfg(windows)]
    last_lease: 0,
    retried_at: None,
});

/// The GPU of a virtual display that Windows doesn't list yet
#[cfg(windows)]
#[derive(Clone, Copy)]
struct Hint {
    adapter: AdapterId,
    lease: u64,
    is_published: bool,
}

/// Where to probe
struct Target {
    /// Empty for the default output
    output: String,
    adapter: Option<AdapterId>,
    identity: String,
    origin: String,
    is_resolved: bool,
}

#[cfg(windows)]
fn describe_adapter(adapter: AdapterId) -> String {
    format!("luid={}:{}", adapter.high, adapter.low)
}

#[cfg(windows)]
impl Target {
    fn new(output: String, adapter: AdapterId, origin: impl Into<String>) -> Self {
        Self {
            output,
            adapter: Some(adapter),
            identity: describe_adapter(adapter),
            origin: origin.into(),
            is_resolved: true,
        }
    }

    /// `opens_output` also finds the output of the GPU, which wakes it up: not for looking
    /// something up in the cache, which clients do often
    fn find(opens_output: bool) -> Self {
        let output = cpp::map_output_name(&settings::get_active_output().to_str());
        let is_active = !output.is_empty() && cpp::is_output_active(&output);
        let captured = win_capture::get_last_wgc_adapter()
            .filter(|(_, name)| is_active && name.eq_ignore_ascii_case(&output))
            .map(|(adapter, _)| adapter);
        let find_adapter = |output: &str| Some(adapter::resolve_output(output).ok()?.id);
        let has_output = |adapter: AdapterId| is_active && find_adapter(&output) == Some(adapter);
        let find_output = |adapter: AdapterId| {
            win_capture::find_capture_output(Some(adapter))
                .map(|(name, _)| name)
                .unwrap_or_default()
        };

        let hint = CACHE.lock().hint;
        if let Some(hint) = hint {
            let adapter = hint.adapter;
            if !opens_output {
                let origin = "pending-virtual-display-adapter-cache-lookup";
                return Self::new(String::new(), adapter, origin);
            }
            // The output may still be the one that is replaced
            let observed = captured
                .map(|adapter| (adapter, "wgc"))
                .or_else(|| Some((find_adapter(&output)?, "dxgi")));
            let Some((observed, source)) = observed else {
                let origin = if hint.is_published {
                    "pending-virtual-display-adapter-awaiting-observation"
                } else {
                    "pending-virtual-display-adapter-before-publication"
                };
                return Self::new(find_output(adapter), adapter, origin);
            };
            let is_same = observed == adapter && has_output(adapter);
            let origin = format!(
                "pending-virtual-display-lookup-{source}{}",
                if is_same {
                    "-active-match"
                } else {
                    "-automatic-output"
                }
            );
            let output = if is_same {
                output
            } else {
                find_output(adapter)
            };
            return Self::new(output, adapter, origin);
        }

        let video = settings::get().video;
        if !video.adapter_name.to_bytes().is_empty() || !video.adapter_pnp_id.to_bytes().is_empty()
        {
            let adapter = match adapter::resolve_configured() {
                Ok(adapter) => adapter.id,
                Err(reason) => {
                    return Self {
                        output,
                        adapter: None,
                        identity: format!("unresolved-configured-adapter={}", reason.get_name()),
                        origin: "configured-adapter-unresolved".into(),
                        is_resolved: false,
                    };
                }
            };
            if !opens_output {
                return Self::new(String::new(), adapter, "configured-adapter-cache-lookup");
            }
            let is_same = has_output(adapter);
            let origin = format!(
                "configured-adapter-{}-output{}",
                if is_same { "active" } else { "automatic" },
                if captured.is_some_and(|captured| captured != adapter) {
                    "-wgc-mismatch"
                } else {
                    ""
                }
            );
            let output = if is_same {
                output
            } else {
                find_output(adapter)
            };
            return Self::new(output, adapter, origin);
        }

        if let Some(adapter) = captured {
            return Self::new(output, adapter, "current-output-wgc");
        }
        if is_active && let Some(adapter) = find_adapter(&output) {
            return Self::new(output, adapter, "current-output-dxgi");
        }
        // The one a stream would capture
        if let Some((output, adapter)) = win_capture::find_capture_output(None) {
            return Self::new(output, adapter, "automatic-output-dxgi");
        }
        // Before the login or without a screen
        if let Ok(Adapter { id: adapter, .. }) = adapter::resolve_preferred() {
            let origin = "preferred-render-adapter-without-capture-output";
            return Self::new(String::new(), adapter, origin);
        }
        Self {
            output: String::new(),
            adapter: None,
            identity: "unresolved-automatic-adapter=not-found|output=".into(),
            origin: "automatic-adapter-unresolved".into(),
            is_resolved: false,
        }
    }
}

#[cfg(not(windows))]
impl Target {
    fn find(_opens_output: bool) -> Self {
        let mut output = cpp::map_output_name(&settings::get_active_output().to_str());
        if !output.is_empty() && !cpp::is_output_active(&output) {
            output.clear();
        }
        Self {
            output,
            adapter: None,
            identity: "platform-default".into(),
            origin: "platform-default".into(),
            is_resolved: true,
        }
    }
}

impl Key {
    fn new(target: &Target) -> Self {
        let video = settings::get().video;
        let amd = &video.amd;
        let describe = |value: OptionalInt| {
            value
                .get()
                .map_or_else(|| "auto".into(), |value| value.to_string())
        };
        let mut settings = format!("{:?}", video.encoder.to_bytes());
        for value in [
            video.hevc_mode,
            video.av1_mode,
            video.pyrowave.into(),
            amd.amd_coder,
            amd.amd_ltr_frames,
            amd.amd_input_queue_size,
            amd.amd_av1_tiles,
        ] {
            settings += &format!("|{value}");
        }
        for value in [
            amd.amd_usage_h264,
            amd.amd_usage_hevc,
            amd.amd_usage_av1,
            amd.amd_rc_h264,
            amd.amd_rc_hevc,
            amd.amd_rc_av1,
            amd.amd_quality_h264,
            amd.amd_quality_hevc,
            amd.amd_quality_av1,
            amd.amd_qvbr_quality_level,
            amd.amd_vbaq,
            amd.amd_preanalysis,
            amd.amd_enforce_hrd,
            amd.amd_lowlatency_mode,
            amd.amd_high_motion_quality_boost,
            amd.amd_smart_access_video,
            amd.amd_av1_screen_content,
            amd.amd_av1_latency_mode,
        ] {
            settings += &format!("|{}", describe(value));
        }
        // An AMD encoder found before can't be used any more then
        #[cfg(windows)]
        {
            settings += &format!("|{}", amd::is_quarantined());
        }
        Self {
            settings,
            adapter: target.identity.clone(),
            origin: target.origin.clone(),
            is_resolved: target.is_resolved,
        }
    }

    fn get_current() -> Self {
        Self::new(&Target::find(false))
    }
}

impl Cache {
    fn get(&self, key: &Key) -> Option<&Success> {
        self.success.as_ref().filter(|success| success.key == *key)
    }

    /// Whether the result has all the settings ask for. What wasn't supported is probed again.
    fn covers(&self, key: &Key) -> bool {
        let video = settings::get().video;
        let Some(success) = self.get(key).filter(|_| key.is_resolved) else {
            return false;
        };
        let has = |mode: i32, capabilities: Capabilities| {
            mode == 1 || capabilities.is_supported && (mode == 2 || capabilities.has_hdr)
        };
        (video.hevc_mode != 3 && video.av1_mode != 3 || success.has_hdr)
            && has(video.hevc_mode, success.hevc)
            && has(video.av1_mode, success.av1)
    }

    fn note_failure(&mut self, key: Key) {
        self.success = None;
        let count = match &self.failure {
            Some((failed, count)) if *failed == key => count + 1,
            _ => 1,
        };
        self.failure = Some((key, count));
        warn!(
            "Encoder probe failed (attempt {count} for this configuration), will retry on next attempt"
        );
    }

    fn log_miss(&self, key: &Key) {
        let Some(success) = &self.success else {
            debug!(
                "Encoder capability cache miss: no successful probe is cached; current_adapter='{}' source={}.",
                key.adapter, key.origin
            );
            return;
        };
        debug!(
            "Encoder capability cache miss: configuration_changed={}, adapter_changed={}, cached_adapter='{}', current_adapter='{}', current_source={}.",
            success.key.settings != key.settings,
            success.key.adapter != key.adapter,
            success.key.adapter,
            key.adapter,
            key.origin
        );
    }
}

fn create_request(format: VideoFormat, reference_frames: i32) -> Request {
    Request {
        stream: StreamConfig {
            width: 1920,
            height: 1080,
            framerate: 60,
            framerate_x100: 6000,
            bitrate_kbps: 1000,
            slices_per_frame: 1,
            reference_frames,
            format,
            is_ten_bit: false,
            is_yuv444: false,
            forces_sdr: false,
            prefers_ten_bit_sdr: false,
            has_rtx_hdr: false,
            has_intra_refresh: false,
            is_vrr_low_latency: false,
            is_efficient: false,
            needs_stable_images: false,
            desk_client: String::new(),
        },
        source: Source::ActiveOutput,
        csc_mode: 1,
        encoding_framerate: 0,
        client_bitrate_kbps: 0,
        rtx_hdr_peak_nits: 1000,
        hides_cursor: false,
        is_quiet_idle: false,
        packet_size: 0,
        is_length_prefixed: false,
        min_parity_shards: 2,
    }
}

fn create_hdr_request(format: VideoFormat) -> Request {
    let mut request = create_request(format, 0);
    request.stream.is_ten_bit = true;
    request.csc_mode = 3;
    request
}

/// Probes one encoder on a display
struct Prober {
    encoder: Encoder,
    /// Of the GPU to use
    adapter: Option<AdapterId>,
    output: String,
    display: Arc<dyn Display>,
}

impl Prober {
    /// Needs no screen where that's possible
    fn open_display(
        encoder: Encoder,
        stream: &StreamConfig,
        output: &str,
        adapter: Option<AdapterId>,
    ) -> Option<Arc<dyn Display>> {
        let memory = encoder.get_memory();
        #[cfg(windows)]
        {
            let _ = output;
            let open = || cpp::open_synthetic_display(memory, stream, adapter, false);
            open().or_else(|| {
                thread::sleep(Duration::from_millis(100));
                open()
            })
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "linux")]
            if encoder == Encoder::Nvenc && adapter.is_none() {
                info!(
                    "NvEnc: using a synthetic GL/CUDA source for encoder-only probing; KMS capture readiness is validated separately"
                );
                return cpp::open_synthetic_display(memory, stream, adapter, false);
            }
            for attempt in 0..2 {
                let display = cpp::open_display(memory, output, stream, adapter, false);
                if display.is_some() {
                    return display;
                }
                thread::sleep(Duration::from_millis(200 + attempt * 100));
            }
            None
        }
    }

    fn is_on_adapter(&self) -> bool {
        self.adapter.is_none() || self.display.get_adapter() == self.adapter
    }

    /// Whether the encoder works, and then whether it writes the colors to its headers
    fn validate(&self, request: &Request) -> Option<bool> {
        // AMD's driver can stall
        #[cfg(windows)]
        let is_amd = self.encoder.is_amd();
        #[cfg(not(windows))]
        let is_amd = false;
        let deadline = Instant::now() + Duration::from_secs(if is_amd { 5 } else { 60 });
        let format = match request.stream.format {
            VideoFormat::H264 => "H.264",
            VideoFormat::Hevc => "HEVC",
            VideoFormat::Av1 => "AV1",
            VideoFormat::Pyrowave => "codec",
        };
        // HEVC and AV1 can fail for a moment
        let attempts = if request.stream.format == VideoFormat::H264 {
            1
        } else {
            3
        };
        for attempt in 1..=attempts {
            let result =
                self.try_encoding(request, deadline, if is_amd { 64 } else { 256 }, format);
            #[cfg(target_os = "linux")]
            if self.encoder == Encoder::Nvenc && session::is_nvenc_quarantined() {
                error!(
                    "NvEnc: native probe teardown was unsafe; rejecting the probe result and quarantining native NVENC until process restart"
                );
                return None;
            }
            if result.is_some() {
                return result;
            }
            if attempt == attempts || is_amd && Instant::now() >= deadline {
                break;
            }
            debug!(
                "Encoder probe: failed to validate {format} config (attempt {attempt}/{attempts}), retrying."
            );
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn create_session(&self, request: &Request, deadline: Instant) -> Result<Session, Error> {
        #[cfg(windows)]
        if self.encoder == Encoder::AmdFfmpeg {
            return amd::create_ffmpeg(&*self.display, request, None, deadline, &|| false)
                .map(|(session, _)| Session::Avcodec(session));
        }
        let input = SessionInput::new(&*self.display, self.encoder, request).ok_or(Error::Input)?;
        Session::new(
            &*self.display,
            self.encoder,
            request,
            input,
            deadline,
            &|| false,
        )
    }

    fn try_encoding(
        &self,
        request: &Request,
        deadline: Instant,
        max_frames: i64,
        format: &str,
    ) -> Option<bool> {
        struct Guard(Option<(Session, Arc<dyn Display>, Encoder)>);
        impl Drop for Guard {
            fn drop(&mut self) {
                if let Some((session, display, encoder)) = self.0.take() {
                    // A driver that hangs must not block later probes
                    #[cfg(windows)]
                    if encoder == Encoder::Nvenc {
                        session::destroy_with_timeout(session, display);
                        return;
                    }
                    session::destroy(session, display, encoder, true);
                }
            }
        }
        let session = self.create_session(request, deadline);
        #[cfg(windows)]
        if self.encoder == Encoder::Amd && request.stream.format == VideoFormat::H264 {
            use crate::amf::Failure;
            let can_pass = matches!(
                session,
                Err(Error::Amd(Failure::EncoderCreate | Failure::EncoderInit))
            );
            amd::RETRIES_NATIVE.store(can_pass, Ordering::Release);
        }
        let mut guard = Guard(Some((session.ok()?, self.display.clone(), self.encoder)));
        let (session, ..) = guard.0.as_mut()?;

        let mut image = self.display.create_image()?;
        if !self.display.fill_placeholder(&mut *image) {
            return None;
        }
        session.convert(&*image)?;
        session.request_idr();
        let started = Instant::now();
        let mut first = None;
        let mut frame = 0;
        while first.is_none() {
            if frame >= max_frames || Instant::now() >= deadline {
                error!(
                    "Encoder probe produced no packet after {frame} submissions in {}ms; treating {format} as unsupported.",
                    started.elapsed().as_millis()
                );
                return None;
            }
            // Its lookahead needs another surface for each frame
            #[cfg(windows)]
            if frame > 0 && matches!(session, Session::Amd(_)) && session.convert(&*image).is_none()
            {
                error!("Encoder probe could not prepare the next native AMF lookahead surface");
                return None;
            }
            frame += 1;
            if !session.encode(frame, None, None, &mut |packet| {
                first.get_or_insert(packet);
            }) {
                return None;
            }
        }
        let packet = first?;
        if !packet.is_idr {
            error!("First packet type is not an IDR frame");
            return None;
        }
        Some(match (&packet.data, request.stream.format) {
            (_, VideoFormat::Av1 | VideoFormat::Pyrowave) => false,
            (PacketData::Bytes(_), _) => true,
            (PacketData::Ffmpeg(packet), VideoFormat::H264) => {
                cbs::has_vui(packet, sys::AV_CODEC_ID_H264)
            }
            (PacketData::Ffmpeg(packet), VideoFormat::Hevc) => {
                cbs::has_vui(packet, sys::AV_CODEC_ID_HEVC)
            }
        })
    }

    fn is_codec_supported(&self, stream: &StreamConfig) -> bool {
        let codec = self.encoder.get_codec(stream.format);
        self.display.is_codec_supported(codec, stream)
    }

    /// `expects_failure` tries first what works if anything does
    fn probe(self, tests: [bool; 2], expects_failure: bool) -> Option<Self> {
        let encoder = self.encoder;
        let limited = create_request(VideoFormat::H264, 1);
        let unlimited = create_request(VideoFormat::H264, 0);
        let mut limited_vui = (!expects_failure)
            .then(|| self.validate(&limited))
            .flatten();
        let Some(vui) = limited_vui.or_else(|| self.validate(&unlimited)) else {
            warn!(
                "Encoder [{}] failed H.264 validation before HEVC/AV1 capability probing completed; higher codec support is unknown",
                encoder.get_name()
            );
            return None;
        };
        if expects_failure {
            limited_vui = self.validate(&limited);
        }
        encoder.update_capabilities(VideoFormat::H264, |capabilities| {
            capabilities.has_vui = vui && limited_vui.unwrap_or(true);
            capabilities.has_reference_limit = limited_vui.is_some();
        });
        let h264_has_limit = limited_vui.is_some();

        for (format, is_tested) in [VideoFormat::Hevc, VideoFormat::Av1].into_iter().zip(tests) {
            let mut capabilities = Capabilities::default();
            if is_tested {
                let limited = create_request(format, 1);
                let unlimited = create_request(format, 0);
                if self.is_codec_supported(&unlimited.stream) {
                    let limited_vui = self.validate(&limited);
                    // If H.264 takes the limit, so does this one if it works at all
                    let vui = if limited_vui.is_some() || h264_has_limit {
                        limited_vui
                    } else {
                        self.validate(&unlimited)
                    };
                    capabilities = Capabilities {
                        is_supported: vui.is_some(),
                        has_reference_limit: limited_vui.is_some(),
                        has_vui: vui == Some(true) && limited_vui.unwrap_or(true),
                        has_hdr: true,
                        has_yuv444: [true; 2],
                    };
                } else {
                    info!(
                        "Encoder [{}] is not supported on this GPU",
                        encoder.get_codec(format)
                    );
                }
            }
            encoder.update_capabilities(format, |current| *current = capabilities);
        }

        for format in ALL_FORMATS {
            let mut request = create_request(format, 0);
            request.stream.is_yuv444 = true;
            let has_yuv444 = encoder.get_capabilities(format).is_supported
                && encoder.can_have_yuv444()
                && self.is_codec_supported(&request.stream)
                && self.validate(&request).is_some();
            encoder.update_capabilities(format, |capabilities| {
                capabilities.has_yuv444 = [has_yuv444, false];
            });
        }
        encoder.update_capabilities(VideoFormat::H264, |capabilities| {
            capabilities.has_hdr = false;
        });
        self.probe_hdr()
    }

    fn probe_hdr(mut self) -> Option<Self> {
        let encoder = self.encoder;
        let request = create_hdr_request(VideoFormat::Hevc);
        // Some captures are SDR only
        let is_possible = [VideoFormat::Hevc, VideoFormat::Av1].iter().any(|format| {
            let codec = encoder.get_codec(*format);
            self.display.is_codec_supported(codec, &request.stream)
        });
        if is_possible {
            // Some GPUs can't have both open
            drop(self.display);
            self.display =
                Self::open_display(encoder, &request.stream, &self.output, self.adapter)?;
            if !self.is_on_adapter() {
                error!(
                    "HDR encoder probe display did not initialize on its required adapter; refusing cross-adapter validation."
                );
                return None;
            }
        }
        for format in [VideoFormat::Hevc, VideoFormat::Av1] {
            if !encoder.get_capabilities(format).is_supported {
                continue;
            }
            let mut request = create_hdr_request(format);
            // Sessions check it
            encoder.update_capabilities(format, |capabilities| capabilities.has_yuv444[1] = true);
            // Some encode HDR in 4:2:0 only
            let has_hdr = is_possible
                && self.is_codec_supported(&request.stream)
                && self.validate(&request).is_some();
            request.stream.is_yuv444 = true;
            let has_yuv444 = has_hdr
                && encoder.can_have_yuv444()
                && self.is_codec_supported(&request.stream)
                && self.validate(&request).is_some();
            encoder.update_capabilities(format, |capabilities| {
                capabilities.has_hdr = has_hdr;
                capabilities.has_yuv444[1] = has_yuv444;
            });
        }
        Some(self)
    }
}

const ALL_FORMATS: [VideoFormat; 3] = [VideoFormat::H264, VideoFormat::Hevc, VideoFormat::Av1];

/// Updates the encoder's capabilities. Returns the GPU it was probed on if it works.
fn validate_encoder(
    encoder: Encoder,
    expects_failure: bool,
    target: &Target,
    adapter: Option<AdapterId>,
) -> Option<Option<AdapterId>> {
    let name = encoder.get_name();
    info!("Trying encoder [{name}]");
    let set_all = |value: bool| {
        for format in ALL_FORMATS {
            encoder.update_capabilities(format, |capabilities| {
                *capabilities = Capabilities {
                    is_supported: value,
                    has_reference_limit: value,
                    has_hdr: value,
                    has_yuv444: [value; 2],
                    has_vui: value,
                };
            });
        }
    };
    let modes = *MODES.lock();
    let tests =
        [modes.hevc, modes.av1].map(|mode| mode >= 2 || mode == 0 && encoder != Encoder::Software);
    // Sessions check them
    set_all(true);
    let request = create_request(VideoFormat::H264, 0);
    let display = Prober::open_display(encoder, &request.stream, &target.output, adapter);
    let Some(display) = display else {
        set_all(false);
        info!("Encoder [{name}] failed");
        return None;
    };
    let prober = Prober {
        encoder,
        adapter,
        output: target.output.clone(),
        display,
    };
    if !prober.is_on_adapter() {
        set_all(false);
        error!(
            "Encoder probe display did not initialize on its required adapter; refusing cross-adapter validation."
        );
        info!("Encoder [{name}] failed");
        return None;
    }
    if !prober.is_codec_supported(&request.stream) {
        set_all(false);
        info!("Encoder [{name}] is not supported on this GPU");
        return None;
    }
    let Some(prober) = prober.probe(tests, expects_failure) else {
        set_all(false);
        info!("Encoder [{name}] failed");
        return None;
    };

    const FORCE_VIDEO_HEADER_REPLACE: u32 = 2;
    let replaces_headers = settings::get().sunshine.flags >> FORCE_VIDEO_HEADER_REPLACE & 1 != 0;
    for (format, label) in [(VideoFormat::H264, "h264"), (VideoFormat::Hevc, "hevc")] {
        encoder.update_capabilities(format, |capabilities| {
            capabilities.has_vui &= !replaces_headers;
        });
        let capabilities = encoder.get_capabilities(format);
        if capabilities.is_supported && !capabilities.has_vui {
            warn!("{name}: {label} missing sps->vui parameters");
        }
    }
    Some(prober.display.get_adapter())
}

struct Candidates<'a> {
    encoders: Vec<Encoder>,
    previous: Option<Encoder>,
    target: &'a Target,
}

impl Candidates<'_> {
    fn validate(&self, encoder: Encoder) -> Option<Option<AdapterId>> {
        let expects_failure = self.previous.is_some_and(|previous| previous != encoder);
        validate_encoder(encoder, expects_failure, self.target, self.target.adapter)
    }

    /// The first that works and is accepted. Those that don't work are removed.
    fn find(
        &mut self,
        is_accepted: impl Fn(Encoder) -> bool,
    ) -> Option<(Encoder, Option<AdapterId>)> {
        let mut index = 0;
        while let Some(&encoder) = self.encoders.get(index) {
            match self.validate(encoder) {
                Some(adapter) if is_accepted(encoder) => return Some((encoder, adapter)),
                Some(_) => index += 1,
                None => {
                    self.encoders.remove(index);
                }
            }
        }
        None
    }

    fn choose(&mut self) -> Option<(Encoder, Option<AdapterId>)> {
        let configured = settings::get().video.encoder;
        let configured = configured.to_str();
        if !configured.is_empty() {
            let wanted = self
                .encoders
                .iter()
                .position(|encoder| encoder.get_name() == configured);
            if let Some(index) = wanted {
                let encoder = self.encoders[index];
                if let Some(adapter) = self.validate(encoder) {
                    relax_modes(encoder);
                    return Some((encoder, adapter));
                }
                self.encoders.remove(index);
            }
            error!("Couldn't find any working encoder matching [{configured}]");
            #[cfg(target_os = "linux")]
            if configured == Encoder::Nvenc.get_name() && Encoder::Nvenc.is_built() {
                error!(
                    "Native NVENC was explicitly selected; refusing automatic fallback to legacy FFmpeg NVENC or another encoder"
                );
                return None;
            }
            #[cfg(windows)]
            if [Encoder::Amd, Encoder::AmdFfmpeg]
                .iter()
                .any(|encoder| encoder.get_name() == configured)
            {
                error!(
                    "An AMD implementation was explicitly selected; refusing automatic fallback to another encoder"
                );
                return None;
            }
        }
        info!(
            "// Testing for available encoders, this may generate errors. You can safely ignore those errors. //"
        );

        let modes = *MODES.lock();
        let wants = [
            (VideoFormat::Hevc, modes.hevc),
            (VideoFormat::Av1, modes.av1),
        ];
        if wants.iter().any(|(_, mode)| *mode >= 2) {
            let found = self.find(|encoder| {
                wants.iter().all(|&(format, mode)| {
                    let capabilities = encoder.get_capabilities(format);
                    (mode < 2 || capabilities.is_supported) && (mode != 3 || capabilities.has_hdr)
                })
            });
            if found.is_some() {
                return found;
            }
            error!("Couldn't find any working encoder that meets HEVC/AV1 requirements");
        }
        let found = self.find(|_| true);
        if let Some((encoder, _)) = found {
            relax_modes(encoder);
            return found;
        }
        error!("Unable to initialize a working video encoder during startup.");
        let video = settings::get().video;
        if video.adapter_name.to_bytes().is_empty() && video.adapter_pnp_id.to_bytes().is_empty() {
            error!("Please check the GPU driver and configured encoder.");
        } else {
            error!(
                "Please ensure the selected GPU is available and its encoder driver is working."
            );
        }
        None
    }
}

/// An encoder that works goes before the formats the settings ask for
fn relax_modes(encoder: Encoder) {
    let mut modes = MODES.lock();
    let Modes { hevc, av1, .. } = &mut *modes;
    for (mode, format, name) in [
        (hevc, VideoFormat::Hevc, "HEVC"),
        (av1, VideoFormat::Av1, "AV1"),
    ] {
        let capabilities = encoder.get_capabilities(format);
        let missing = match *mode {
            3 if !capabilities.has_hdr => " Main10",
            2 if !capabilities.is_supported => "",
            _ => continue,
        };
        warn!(
            "Encoder [{}] does not support {name}{missing} on this system",
            encoder.get_name()
        );
        *mode = 0;
    }
}

/// Whether an encoder works, from the cache if it was probed with the same settings and GPU. Not
/// while a stream runs.
pub fn probe_encoders() -> bool {
    static PROBE: Mutex<()> = Mutex::new(());
    let _probe = PROBE.lock();
    let target = Target::find(true);
    let key = Key::new(&target);
    CACHE.lock().attempted = Some(key.clone());
    #[cfg(windows)]
    log_target(&target, &key);
    if CACHE.lock().covers(&key) {
        debug!("Encoder probe skipped (cached success).");
        return true;
    }
    let previous = *MODES.lock();
    let is_found = probe(&target, &key);
    let mut cache = CACHE.lock();
    cache.attempted = Some(key.clone());
    if !is_found {
        cache.note_failure(key);
        *MODES.lock() = previous;
    }
    is_found
}

#[cfg(windows)]
fn log_target(target: &Target, key: &Key) {
    let video = settings::get().video;
    let (status, name, pnp_id) = match adapter::resolve_configured() {
        Ok(adapter) => ("resolved", adapter.description, adapter.pnp_id),
        Err(reason) => (reason.get_name(), String::new(), String::new()),
    };
    let wgc = win_capture::get_last_wgc_adapter();
    info!(
        "Encoder probe adapter identity: configured_name='{}', configured_pnp_id='{}', resolution={}, resolved_name='{}', resolved_pnp_id='{}', configured_output='{}', probe_output='{}', wgc_luid={}, effective_cache_adapter='{}', effective_cache_source={}.",
        video.adapter_name.to_str(),
        video.adapter_pnp_id.to_str(),
        status,
        name,
        pnp_id,
        settings::get_active_output().to_str(),
        target.output,
        wgc.map_or_else(
            || "<none>".into(),
            |(adapter, _)| format!("{}:{}", adapter.high, adapter.low)
        ),
        key.adapter,
        key.origin
    );
}

fn probe(target: &Target, key: &Key) -> bool {
    let video = settings::get().video;
    #[cfg(not(target_os = "macos"))]
    let configured = video.encoder.to_str();
    {
        let mut modes = MODES.lock();
        *modes = Modes {
            hevc: video.hevc_mode,
            av1: video.av1_mode,
            pyrowave: modes.pyrowave,
            ..Modes::default()
        };
    }
    #[cfg_attr(target_os = "macos", allow(unused_mut))]
    let mut encoders = Encoder::get_all();
    // Automatically the native encoders come first, and FFmpeg's only if they don't work
    #[cfg(target_os = "linux")]
    if configured == Encoder::NvencFfmpeg.get_name() {
        encoders.retain(|encoder| *encoder != Encoder::Nvenc);
    }
    #[cfg(windows)]
    if !configured.is_empty() && configured != Encoder::Amd.get_name() {
        encoders.retain(|encoder| *encoder != Encoder::Amd);
    }
    let mut candidates = Candidates {
        encoders,
        previous: encoder::get_chosen(),
        target,
    };
    let Some((encoder, adapter)) = candidates.choose() else {
        return false;
    };
    info!("");
    info!("// Ignore any errors mentioned above, they are not relevant. //");
    info!("");

    #[cfg(windows)]
    {
        if encoder == Encoder::Amd && configured.is_empty() {
            let is_available =
                validate_encoder(Encoder::AmdFfmpeg, true, target, adapter.or(target.adapter))
                    .is_some();
            info!(
                "AMF: native is the automatic default; compatible FFmpeg initialization rollback is {}",
                if is_available {
                    "available"
                } else {
                    "unavailable"
                }
            );
            if amd::is_quarantined() {
                error!(
                    "AMF: capability probing left the runtime quarantined; refusing to start an AMD stream"
                );
                return false;
            }
        }
        if encoder == Encoder::Software {
            error!("No hardware encoder passed validation; the SOFTWARE encoder was selected.");
            error!(
                "If this system has an AMD GPU, hardware encoding is NOT active. Check the AMD driver and FFmpeg AMF availability; automatic AMD selection prefers native AMF, with FFmpeg AMF available for compatible initialization failures."
            );
        }
    }

    let [h264, hevc, av1] = ALL_FORMATS.map(|format| encoder.get_capabilities(format));
    for (format, capabilities, name) in [
        (VideoFormat::H264, h264, "H.264"),
        (VideoFormat::Hevc, hevc, "HEVC"),
        (VideoFormat::Av1, av1, "AV1"),
    ] {
        if !capabilities.is_supported {
            continue;
        }
        debug!("{name}: {capabilities:?}");
        info!(
            "Found {name} encoder: {} [{}]",
            encoder.get_codec(format),
            encoder.get_name()
        );
    }
    // It doesn't need the encoder, only its GPU
    let pyrowave = probe_pyrowave(adapter.or(target.adapter));
    let modes = {
        let mut modes = MODES.lock();
        let Modes {
            hevc: hevc_mode,
            av1: av1_mode,
            ..
        } = &mut *modes;
        for (mode, capabilities) in [(hevc_mode, hevc), (av1_mode, av1)] {
            if *mode == 0 {
                *mode = match capabilities {
                    Capabilities {
                        is_supported: false,
                        ..
                    } => 1,
                    Capabilities { has_hdr: false, .. } => 2,
                    _ => 3,
                };
            }
        }
        modes.pyrowave = pyrowave;
        modes.has_yuv444 = [h264, hevc, av1].map(|codec| codec.has_yuv444);
        modes.can_invalidate_references = encoder.can_invalidate_references();
        *modes
    };

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut key = key.clone();
    #[cfg(windows)]
    {
        if target.adapter.is_some() && adapter != target.adapter {
            error!(
                "Encoder validation did not produce an observed adapter matching its required adapter; refusing to publish or cache its selection."
            );
            return false;
        }
        // The result belongs to the GPU that was probed
        key.origin = if adapter.is_some() {
            "actual-probe-display"
        } else {
            "actual-probe-display-unavailable"
        }
        .into();
        key.is_resolved = adapter.is_some();
        key.adapter = adapter.map_or_else(
            || "unresolved-actual-probe-adapter".into(),
            describe_adapter,
        );
    }
    let mut cache = CACHE.lock();
    if key.is_resolved {
        cache.failure = None;
        cache.success = Some(Success {
            key,
            has_hdr: hevc.has_hdr || av1.has_hdr,
            hevc,
            av1,
            modes,
        });
    } else {
        cache.success = None;
        warn!(
            "Encoder probe succeeded but its effective adapter identity is unresolved; refusing to cache positive capabilities (identity='{}', source={}).",
            key.adapter, key.origin
        );
    }
    encoder::choose(encoder);
    true
}

fn probe_pyrowave(adapter: Option<AdapterId>) -> c_int {
    if !settings::get().video.pyrowave {
        info!("PyroWave is disabled by configuration");
        return 1;
    }
    let started = Instant::now();
    match cpp::probe_pyrowave(adapter) {
        Ok(()) => {
            info!(
                "Found PyroWave encoder [Vulkan] (probe took {:.4} ms)",
                started.elapsed().as_secs_f64() * 1000.0
            );
            2
        }
        Err(reason) => {
            if !reason.is_empty() {
                info!("PyroWave is unavailable: {reason}");
            }
            1
        }
    }
}

/// Whether the encoders were probed with the current settings and GPU, successfully or not
pub fn has_attempted_probe() -> bool {
    let key = Key::get_current();
    CACHE.lock().attempted == Some(key)
}

pub fn has_successful_probe() -> bool {
    let key = Key::get_current();
    CACHE.lock().get(&key).is_some()
}

/// What the current GPU can do, None if that isn't known. `probes` finds out then, but looks
/// again after a failure only every 10 seconds.
fn get_advertised_modes(probes: bool, adapter: &mut String) -> Option<Modes> {
    let mut key = Key::get_current();
    if probes && CACHE.lock().get(&key).is_none() {
        let is_retry = CACHE.lock().attempted.as_ref() == Some(&key);
        let is_due = {
            let mut cache = CACHE.lock();
            let is_due = !is_retry
                || cache
                    .retried_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(10));
            if is_retry && is_due {
                cache.retried_at = Some(Instant::now());
            }
            is_due
        };
        if is_due {
            info!(
                "{}",
                if is_retry {
                    "Encoder capabilities lack a successful probe for the current adapter identity; re-probing before advertisement."
                } else {
                    "Encoder capabilities are unprobed for the current adapter identity; probing encoders now."
                }
            );
            if !probe_encoders() {
                warn!(
                    "Encoder probe failed before HTTP capability advertisement; reporting current encoder capabilities."
                );
            }
            key = Key::get_current();
        }
    }
    let cache = CACHE.lock();
    let modes = cache.get(&key).map(|success| success.modes);
    if modes.is_none() {
        cache.log_miss(&key);
    }
    *adapter = key.adapter;
    modes
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_probe_encoders() -> bool {
    probe_encoders()
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_has_attempted_probe() -> bool {
    has_attempted_probe()
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_has_successful_probe() -> bool {
    has_successful_probe()
}

#[unsafe(no_mangle)]
extern "C" fn rust_video_has_failed_probe() -> bool {
    CACHE.lock().failure.is_some()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_video_get_advertised_modes(
    probes: bool,
    modes: *mut Modes,
    context: *mut c_void,
    write_adapter: WriteBytes,
) -> bool {
    let mut adapter = String::new();
    let result = get_advertised_modes(probes, &mut adapter);
    unsafe {
        *modes = result.unwrap_or_default();
        write_adapter(context, adapter.as_ptr(), adapter.len());
    }
    result.is_some()
}

/// Expects the encoders on this GPU until the lease is cleared or another set
#[cfg(windows)]
fn set_adapter_hint(adapter: AdapterId) -> u64 {
    let mut cache = CACHE.lock();
    cache.last_lease += 1;
    let lease = cache.last_lease;
    cache.hint = Some(Hint {
        adapter,
        lease,
        is_published: false,
    });
    lease
}

/// Expects them where a virtual display will be
#[cfg(windows)]
pub fn set_preferred_adapter_hint() -> Option<u64> {
    adapter::resolve_preferred()
        .inspect_err(|reason| {
            warn!(
                "Cannot publish the pending virtual-display adapter identity before creation (status={}).",
                reason.get_name()
            );
        })
        .ok()
        .map(|adapter| set_adapter_hint(adapter.id))
}

/// The virtual display is there, so its GPU can be checked
#[cfg(windows)]
pub fn mark_adapter_hint_ready(lease: u64) {
    if let Some(hint) = &mut CACHE.lock().hint
        && hint.lease == lease
    {
        hint.is_published = true;
        debug!(
            "Pending virtual-display adapter identity is ready for WGC verification (lease={lease})."
        );
    }
}

#[cfg(windows)]
pub fn clear_adapter_hint(lease: u64) {
    CACHE.lock().hint.take_if(|hint| hint.lease == lease);
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_video_clear_adapter_hint(lease: u64) {
    clear_adapter_hint(lease);
}

/// 0 for none
#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_video_set_preferred_adapter_hint() -> u64 {
    set_preferred_adapter_hint().unwrap_or(0)
}

/// Returns whether the encoders are known
#[cfg(windows)]
#[unsafe(no_mangle)]
extern "C" fn rust_video_probe_at_startup(is_streaming: extern "C" fn() -> bool) -> bool {
    const ATTEMPTS: u32 = 2;
    const DISABLED: i32 = 0;
    let hint = (settings::get().video.virtual_display_mode != DISABLED)
        .then(set_preferred_adapter_hint)
        .flatten();
    let probe = || {
        let mut attempts = 0;
        loop {
            if attempts > 0 && attempts < ATTEMPTS {
                thread::sleep(Duration::from_millis(250));
            }
            if has_successful_probe() {
                debug!(
                    "Startup encoder probe skipped; a successful adapter-scoped cache already exists."
                );
                return true;
            }
            if is_streaming() {
                debug!(
                    "Startup encoder probe stopped; a streaming session owns the runtime lifecycle."
                );
                return false;
            }
            if dhclient::is_shutdown_requested() {
                return false;
            }
            if attempts == ATTEMPTS {
                error!(
                    "Startup encoder probing reached its terminal retry limit without a successful cache."
                );
                return false;
            }
            if attempts > 0 {
                warn!(
                    "Startup encoder probe failed; retrying without waiting for desktop publication (attempt {}/{ATTEMPTS}).",
                    attempts + 1
                );
            }
            attempts += 1;
            if probe_encoders() {
                info!("Startup encoder probe produced a successful adapter-scoped cache.");
                return true;
            }
        }
    };
    let has_encoders = probe();
    if let Some(lease) = hint {
        clear_adapter_hint(lease);
    }
    has_encoders
}
