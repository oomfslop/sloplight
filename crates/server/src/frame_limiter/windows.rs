//! Limits a stream's frame rate with RTSS or the NVIDIA driver

use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use log::{debug, info, warn};
use serde_json::{Value, json};

use super::{RawRequest, Request, normalize_framegen_provider, rounded_fps_from_millihz};
use crate::apps::App;
use crate::http::RawStr;
use crate::launch::{LaunchSession, is_virtual_display_selection};
use crate::settings::{self, Settings, StreamSettings, Text};
use crate::{nvcp, rtss};

#[repr(C)]
struct RawAdapter {
    is_resolved: bool,
    vendor_id: u32,
    description: RawStr,
    status: RawStr,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Platform {
    has_nvidia_gpu: extern "C" fn() -> bool,
    /// The adapter that renders the stream's display
    resolve_adapter: unsafe extern "C" fn(
        uses_virtual_display: bool,
        context: *mut c_void,
        write: unsafe extern "C" fn(context: *mut c_void, adapter: *const RawAdapter),
    ),
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

fn platform() -> &'static Platform {
    PLATFORM
        .get()
        .expect("rust_frame_limiter_init wasn't called")
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_limiter_init(platform: *const Platform) {
    let _ = PLATFORM.set(unsafe { *platform });
}

struct Adapter {
    is_nvidia: bool,
    vendor_id: u32,
    description: String,
    status: String,
}

fn resolve_adapter(uses_virtual_display: bool) -> Adapter {
    unsafe extern "C" fn write(context: *mut c_void, adapter: *const RawAdapter) {
        const NVIDIA: u32 = 0x10DE;
        let adapter = unsafe { &*adapter };
        let to_string =
            |text: &RawStr| String::from_utf8_lossy(unsafe { text.as_bytes() }).into_owned();
        unsafe {
            *context.cast::<Adapter>() = Adapter {
                is_nvidia: adapter.is_resolved && adapter.vendor_id == NVIDIA,
                vendor_id: adapter.vendor_id,
                description: to_string(&adapter.description),
                status: to_string(&adapter.status),
            };
        }
    }
    let mut adapter = get_unknown_adapter();
    unsafe {
        (platform().resolve_adapter)(uses_virtual_display, (&raw mut adapter).cast(), write);
    }
    adapter
}

fn get_unknown_adapter() -> Adapter {
    Adapter {
        is_nvidia: false,
        vendor_id: 0,
        description: String::new(),
        status: "unknown".into(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Provider {
    None,
    Auto,
    Rtss,
    Nvcp,
}

impl Provider {
    fn parse(value: Text) -> Provider {
        let normalized = value
            .to_str()
            .replace(['-', '_', ' '], "")
            .to_ascii_lowercase();
        match normalized.as_str() {
            "rtss" => Provider::Rtss,
            "nvidiacontrolpanel" | "nvidia" | "nvcp" => Provider::Nvcp,
            "none" | "disabled" => Provider::None,
            _ => Provider::Auto,
        }
    }

    fn get_name(self) -> &'static str {
        match self {
            Provider::None => "none",
            Provider::Auto => "auto",
            Provider::Rtss => "rtss",
            Provider::Nvcp => "nvidia-control-panel",
        }
    }

    fn may_use_rtss(self) -> bool {
        matches!(self, Provider::Auto | Provider::Rtss)
    }
}

/// How a stream is limited, resolved from its request and the settings when it starts
struct Policy {
    limit_millihz: u32,
    lossless_rtss_limit: i32,
    framegen_provider: &'static str,
    frame_generation_enabled: bool,
    uses_virtual_display: bool,
    /// Frame generation on a physical display
    has_physical_framegen: bool,
    limits_virtual_display: bool,
}

impl Policy {
    fn new(request: &Request, settings: &Settings) -> Policy {
        let framegen_provider = normalize_framegen_provider(request.frame_generation_provider);
        let frame_generation_enabled = request.frame_generation_enabled
            || framegen_provider != "lossless-scaling"
            || request.lossless_scaling_framegen;
        let uses_virtual_display = request.uses_virtual_display;
        Policy {
            limit_millihz: request.get_limit(settings.frame_limiter.fps_limit_millihz),
            lossless_rtss_limit: request.lossless_rtss_limit.unwrap_or(0).max(0),
            framegen_provider,
            frame_generation_enabled,
            uses_virtual_display,
            has_physical_framegen: frame_generation_enabled && !uses_virtual_display,
            limits_virtual_display: uses_virtual_display
                && settings.frame_limiter.is_virtual_display_limiter_enabled(),
        }
    }

    /// Whether the stream needs a limit whatever the settings say
    fn needs_limit(&self) -> bool {
        self.limits_virtual_display || self.has_physical_framegen
    }

    fn is_limited(&self, settings: &Settings) -> bool {
        settings.frame_limiter.enable || self.needs_limit() || self.lossless_rtss_limit > 0
    }

    fn uses_smooth_motion(&self) -> bool {
        self.framegen_provider == "nvidia-smooth-motion"
    }

    /// Game-provided frame generation keeps the low-latency path even when the settings let RTSS
    /// replace it. An explicit app or client RTSS mode is the user's strongest opt-in.
    fn is_reflex_required(&self, allows_override: bool, is_sync_overridden: bool) -> bool {
        self.uses_virtual_display
            && self.limits_virtual_display
            && !is_sync_overridden
            && (self.framegen_provider == "game-provided" || !allows_override)
    }

    fn get_sync_limiter(&self, is_adapter_nvidia: bool) -> &'static [u8] {
        // Smooth Motion needs RTSS to pace the generated frames from their front edge
        let uses_reflex = is_adapter_nvidia
            && !self.uses_smooth_motion()
            && (self.limits_virtual_display || self.framegen_provider == "game-provided");
        if uses_reflex {
            b"nvidia reflex"
        } else {
            b"front edge sync"
        }
    }
}

struct State {
    /// Set while the stream waits to be limited
    policy: Option<Policy>,
    is_streaming: bool,
    provider: Provider,
    uses_nvcp: bool,
    /// Its recovery may launch RTSS even if another provider is selected
    needs_rtss_cleanup: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    policy: None,
    is_streaming: false,
    provider: Provider::None,
    uses_nvcp: false,
    needs_rtss_cleanup: false,
});

fn lock_state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The FPS as RTSS's fraction
fn to_fraction(millihz: u32) -> (i32, i32) {
    let (mut divisor, mut rest) = (1000, millihz);
    while rest != 0 {
        (divisor, rest) = (rest, divisor % rest);
    }
    ((millihz / divisor) as i32, (1000 / divisor) as i32)
}

/// Whether a limiter took the stream
fn apply_limiter(
    state: &mut State,
    settings: &Settings,
    millihz: u32,
    fps: i32,
    disables_vsync: bool,
    uses_smooth_motion: bool,
) -> bool {
    let configured = Provider::parse(settings.frame_limiter.provider);
    let mut tries_nvcp = configured == Provider::Nvcp;
    if configured.may_use_rtss() {
        // The start also audits RTSS's durable recovery snapshot, so a broken or removed RTSS
        // can't bypass an unresolved mutation and hand the stream to another limiter
        state.needs_rtss_cleanup = true;
        let (numerator, denominator) = to_fraction(millihz);
        let result = rtss::start_streaming(
            settings.frame_limiter.enable,
            &settings.rtss.frame_limit_type.to_str(),
            numerator,
            denominator,
        );
        if result != rtss::SAFE_TO_FALLBACK {
            state.provider = Provider::Rtss;
            if result == rtss::APPLIED {
                info!("Frame limiter provider 'rtss' applied");
            } else {
                warn!(
                    "RTSS retained exclusive frame-limiter ownership, but the requested limit was not confirmed"
                );
            }
            return true;
        }
        warn!("Frame limiter provider 'rtss' failed to apply limit");
        tries_nvcp = configured == Provider::Auto;
        if !tries_nvcp && rtss::are_hooks_stalled() {
            warn!("RTSS is stalled; falling back to the NVIDIA driver frame limiter");
            tries_nvcp = true;
        }
    }
    if !tries_nvcp {
        return false;
    }
    if !nvcp::is_available() {
        warn!("Frame limiter provider 'nvidia-control-panel' not available");
        return false;
    }
    state.needs_rtss_cleanup = true;
    if rtss::audit_pending_recovery() {
        state.provider = Provider::Rtss;
        warn!(
            "RTSS retained exclusive frame-limiter ownership because its state could not be resolved; the configured provider was skipped"
        );
        return true;
    }
    if !millihz.is_multiple_of(1000) {
        warn!(
            "NVIDIA Control Panel only supports whole-number frame limits; rounding {} FPS to {fps} FPS.",
            f64::from(millihz) / 1000.0
        );
    }
    if nvcp::start_streaming(fps, true, false, disables_vsync, uses_smooth_motion) {
        state.provider = Provider::Nvcp;
        state.uses_nvcp = true;
        info!("Frame limiter provider 'nvidia-control-panel' applied");
        return true;
    }
    warn!("Frame limiter provider 'nvidia-control-panel' failed to apply limit");
    false
}

fn start(state: &mut State, policy: &Policy) {
    state.is_streaming = true;
    let mut settings = settings::get();
    let limiter = &settings.frame_limiter;
    let has_nvidia_gpu = (platform().has_nvidia_gpu)();
    let nvcp_ready = nvcp::is_available();
    let uses_smooth_motion = policy.uses_smooth_motion() && has_nvidia_gpu;
    let disables_vsync = limiter.disable_vsync && has_nvidia_gpu && nvcp_ready;

    let allows_override = settings.rtss.allow_virtual_display_override;
    let is_sync_overridden = settings::has_override("rtss_frame_limit_type");
    let reflex_required = policy.is_reflex_required(allows_override, is_sync_overridden);
    let keeps_sync =
        is_sync_overridden || (policy.uses_virtual_display && allows_override && !reflex_required);
    let configured = Provider::parse(limiter.provider);
    let is_limited = policy.is_limited(&settings);

    let mut adapter = get_unknown_adapter();
    if policy.needs_limit() {
        let mut stream = StreamSettings {
            enable_frame_limiter: true,
            frame_limiter_provider: None,
            rtss_frame_limit_type: None,
            capture: None,
        };
        if policy.has_physical_framegen
            && configured == Provider::Auto
            && !settings::has_override("frame_limiter_provider")
        {
            stream.frame_limiter_provider = Some(Text::new(b"rtss"));
        }
        if configured.may_use_rtss() && !keeps_sync {
            adapter = resolve_adapter(policy.uses_virtual_display);
            stream.rtss_frame_limit_type =
                Some(Text::new(policy.get_sync_limiter(adapter.is_nvidia)));
        }
        if policy.has_physical_framegen && settings.video.capture.to_bytes().is_empty() {
            stream.capture = Some(Text::new(b"ddx"));
        }
        settings::set_stream_settings(Some(stream));
        settings = settings::get();
    }

    let millihz = policy.limit_millihz;
    let fps = if millihz > 0 {
        rounded_fps_from_millihz(millihz).max(1)
    } else {
        0
    };
    debug!(
        "Frame limiter decision: configured_provider={} effective_limit={} effective_limit_millihz={millihz} capture_fix=false lossless_rtss_limit={} frame_generation_provider={} frame_generation_enabled={} uses_virtual_display={} physical_framegen_capture={} auto_virtual_framegen_limiter={} rtss_virtual_display_override={allows_override} rtss_virtual_display_reflex_required={reflex_required} nvidia_gpu={has_nvidia_gpu} stream_adapter='{}' stream_adapter_resolution={} stream_adapter_vendor={} nvcp_ready={nvcp_ready} want_nv_vsync_override={disables_vsync} want_smooth_motion={uses_smooth_motion}",
        Provider::parse(settings.frame_limiter.provider).get_name(),
        f64::from(millihz) / 1000.0,
        policy.lossless_rtss_limit,
        policy.framegen_provider,
        policy.frame_generation_enabled,
        policy.uses_virtual_display,
        policy.has_physical_framegen,
        policy.limits_virtual_display,
        adapter.description,
        adapter.status,
        adapter.vendor_id,
    );

    if is_limited
        && !apply_limiter(
            state,
            &settings,
            millihz,
            fps,
            disables_vsync,
            uses_smooth_motion,
        )
        && configured != Provider::None
    {
        warn!("Frame limiter enabled but no provider applied");
    }

    let disables_nv_limit = state.provider == Provider::Rtss && has_nvidia_gpu && nvcp_ready;
    if !state.uses_nvcp && (disables_nv_limit || disables_vsync || uses_smooth_motion) {
        state.uses_nvcp = true;
        let is_applied = nvcp::start_streaming(
            fps,
            false,
            disables_nv_limit,
            disables_vsync,
            uses_smooth_motion,
        );
        if uses_smooth_motion && !is_applied {
            warn!("Requested NVIDIA Smooth Motion but NVIDIA Control Panel overrides failed");
        }
    }
}

/// Starts RTSS before a game does, so that it can hook it
fn warm_up(request: &Request) {
    let settings = settings::get();
    let policy = Policy::new(request, &settings);
    let uses_rtss = Provider::parse(settings.frame_limiter.provider).may_use_rtss()
        || (policy.needs_limit() && !settings::has_override("frame_limiter_provider"));
    if policy.is_limited(&settings) && uses_rtss && rtss::get_status().is_configured() {
        rtss::warm_up();
    }
}

pub fn prepare_launch(session: &LaunchSession) {
    warm_up(&session.get_limiter_request(session.lossless_scaling_rtss_limit));
}

/// Prepares the launch of an app that waited for the login. True to wait for RTSS.
pub fn prepare_deferred_launch(app: &App, lossless_rtss_limit: Option<i32>) -> bool {
    let settings = settings::get();
    let has_framegen =
        app.frame_generation_enabled || app.gen1_framegen_fix || app.gen2_framegen_fix;
    if !settings.frame_limiter.enable && !has_framegen && lossless_rtss_limit.is_none() {
        return false;
    }
    let accepts_sudovda_alias = !crate::dhhost::uses_sunshine_driver();
    let has_physical_output = app.output_name_override.as_ref().is_some_and(|output| {
        !output.is_empty() && !is_virtual_display_selection(output, accepts_sudovda_alias)
    });
    let uses_virtual_display = !has_physical_output
        && app.virtual_display_mode_override.map_or(
            app.virtual_screen || settings.video.virtual_display_mode != 0,
            |mode| mode != 0,
        );
    warm_up(&Request {
        fps: 0,
        display_refresh_millihz: 0,
        frame_generation_enabled: app.frame_generation_enabled,
        lossless_scaling_framegen: app.lossless_scaling_framegen,
        frame_generation_provider: &app.frame_generation_provider,
        lossless_rtss_limit,
        uses_virtual_display,
    });
    let provider = settings.frame_limiter.provider.to_str();
    rtss::get_status().is_configured()
        && (has_framegen
            || provider.is_empty()
            || provider.eq_ignore_ascii_case("auto")
            || provider.eq_ignore_ascii_case("rtss"))
}

/// For the web UI
pub fn get_status() -> Value {
    let state = lock_state();
    let limiter = settings::get().frame_limiter;
    json!({
        "enabled": limiter.enable,
        "configured_provider": Provider::parse(limiter.provider).get_name(),
        "active_provider": state.provider.get_name(),
        "nvidia_available": (platform().has_nvidia_gpu)(),
        "nvcp_ready": nvcp::is_available(),
        "disable_vsync": limiter.disable_vsync,
    })
}

pub fn set_stream(raw: &RawRequest) {
    let provider = raw.get_provider();
    let policy = Policy::new(&raw.to_request(&provider), &settings::get());
    lock_state().policy = Some(policy);
}

pub fn start_stream() {
    let mut state = lock_state();
    let Some(policy) = state.policy.take() else {
        return;
    };
    if state.is_streaming {
        debug!("Frame limiter start ignored for existing rtsp owner.");
        return;
    }
    start(&mut state, &policy);
}

pub fn stop_stream(keeps_rtss: bool) {
    let mut state = lock_state();
    if !state.is_streaming {
        return;
    }
    settings::set_stream_settings(None);
    if state.needs_rtss_cleanup {
        rtss::stop_streaming(keeps_rtss);
    }
    if state.uses_nvcp {
        nvcp::stop_streaming();
    }
    state.is_streaming = false;
    state.provider = Provider::None;
    state.uses_nvcp = false;
    state.needs_rtss_cleanup = false;
}
