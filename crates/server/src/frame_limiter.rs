//! How a stream's frame rate is limited: RTSS or the NVIDIA driver on Windows, MangoHud or Proton
//! on Linux

#[cfg(target_os = "linux")]
#[path = "frame_limiter/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "frame_limiter/windows.rs"]
mod platform;

#[cfg(any(windows, target_os = "linux"))]
use std::ffi::c_int;

use serde_json::{Map, Value};

#[cfg(windows)]
pub use platform::{get_status, prepare_deferred_launch, prepare_launch};
#[cfg(target_os = "linux")]
pub use platform::{prepare_app, stop_application};

#[cfg(any(windows, target_os = "linux"))]
use crate::http::RawStr;
use crate::settings;

pub fn normalize_framegen_provider(value: &str) -> &'static str {
    let normalized: String = value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match normalized.as_str() {
        "nvidia" | "smoothmotion" | "nvidiasmoothmotion" => "nvidia-smooth-motion",
        "game" | "gameprovided" | "gameprovider" => "game-provided",
        _ => "lossless-scaling",
    }
}

pub fn saturating_refresh_millihz(millihz: u32, multiplier: i32) -> u32 {
    if millihz == 0 || multiplier <= 1 {
        return millihz;
    }
    millihz.saturating_mul(multiplier as u32)
}

pub fn rounded_fps_from_millihz(millihz: u32) -> i32 {
    ((u64::from(millihz) + 500) / 1000).min(i32::MAX as u64) as i32
}

/// What a stream or an app launch says about its frames
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Request<'a> {
    pub fps: i32,
    /// The client's exact display refresh, 0 to use the fps
    pub display_refresh_millihz: u32,
    pub frame_generation_enabled: bool,
    pub lossless_scaling_framegen: bool,
    pub frame_generation_provider: &'a str,
    pub lossless_rtss_limit: Option<i32>,
    pub uses_virtual_display: bool,
}

#[cfg(any(windows, target_os = "linux"))]
impl Request<'_> {
    /// The limit in millihertz, 0 for none. A configured limit wins over the stream's.
    fn get_limit(&self, configured_millihz: u32) -> u32 {
        let to_millihz = |fps: i32| saturating_refresh_millihz(fps.max(0) as u32, 1000);
        let limit = if configured_millihz > 0 {
            configured_millihz
        } else if let Some(limit) = self.lossless_rtss_limit.filter(|limit| *limit > 0) {
            to_millihz(limit)
        } else if self.display_refresh_millihz > 0 {
            self.display_refresh_millihz
        } else {
            to_millihz(self.fps)
        };
        limit.min(1_000_000)
    }
}

/// A stream as C++ knows it
#[cfg(any(windows, target_os = "linux"))]
#[repr(C)]
struct RawRequest {
    fps: c_int,
    display_refresh_millihz: u32,
    lossless_rtss_limit: c_int,
    lossless_target_fps: c_int,
    frame_generation_provider: RawStr,
    frame_generation_enabled: bool,
    lossless_scaling_framegen: bool,
    uses_virtual_display: bool,
    #[cfg(target_os = "linux")]
    is_10_bit: bool,
    #[cfg(target_os = "linux")]
    prefers_sdr_10bit: bool,
    #[cfg(target_os = "linux")]
    forces_sdr: bool,
}

#[cfg(any(windows, target_os = "linux"))]
impl RawRequest {
    fn get_provider(&self) -> String {
        String::from_utf8_lossy(unsafe { self.frame_generation_provider.as_bytes() }).into_owned()
    }

    fn to_request<'a>(&self, provider: &'a str) -> Request<'a> {
        let uses_lossless =
            self.lossless_scaling_framegen && provider.eq_ignore_ascii_case("lossless-scaling");
        // Without its own limit, Lossless Scaling doubles the game's rate
        let limit = if self.lossless_rtss_limit > 0 {
            self.lossless_rtss_limit
        } else {
            (self.lossless_target_fps.max(0) as u32).div_ceil(2) as c_int
        };
        Request {
            fps: self.fps,
            display_refresh_millihz: self.display_refresh_millihz,
            frame_generation_enabled: self.frame_generation_enabled,
            lossless_scaling_framegen: self.lossless_scaling_framegen,
            frame_generation_provider: provider,
            lossless_rtss_limit: (uses_lossless && limit > 0).then_some(limit),
            uses_virtual_display: self.uses_virtual_display,
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_frame_limiter_set_stream(request: *const RawRequest) {
    platform::set_stream(unsafe { &*request });
}

#[cfg(any(windows, target_os = "linux"))]
#[unsafe(no_mangle)]
extern "C" fn rust_frame_limiter_start() {
    platform::start_stream();
}

#[cfg(any(windows, target_os = "linux"))]
#[unsafe(no_mangle)]
extern "C" fn rust_frame_limiter_stop(keeps_rtss: bool) {
    platform::stop_stream(keeps_rtss);
}

/// The Linux limiters a provider setting selects
pub struct LinuxProvider {
    pub is_mangohud: bool,
    pub is_proton: bool,
    /// Proton limits, MangoHud only shows its overlay
    pub has_overlay: bool,
}

pub fn parse_linux_provider(provider: &str) -> LinuxProvider {
    let normalized: String = provider
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '-' | '_' | '+' | ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'
            )
        })
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let has_overlay = matches!(
        normalized.as_str(),
        "" | "auto" | "mangohudproton" | "protonmangohud"
    );
    LinuxProvider {
        is_mangohud: normalized == "mangohud",
        is_proton: has_overlay || normalized == "proton",
        has_overlay,
    }
}

/// The /serverinfo fields. They describe the configuration, not whether a particular game's
/// limiter was applied: app and client overrides are resolved at launch.
pub fn get_server_info() -> Map<String, Value> {
    let settings = settings::get();
    let limiter = settings.frame_limiter;
    let provider = limiter.provider.to_str();
    let is_supported = !cfg!(target_os = "macos");
    let is_selected = if cfg!(windows) {
        !provider.eq_ignore_ascii_case("none") && !provider.eq_ignore_ascii_case("disabled")
    } else {
        let provider = parse_linux_provider(&provider);
        provider.is_mangohud || provider.is_proton
    };
    // Virtual displays are limited independently of the manual switch
    let limits_virtual_displays = limiter.is_virtual_display_limiter_enabled();
    let is_automatic = settings.video.virtual_display_mode != 0 && limits_virtual_displays;
    let is_enabled = if cfg!(windows) {
        is_automatic || (limiter.enable && is_selected)
    } else {
        is_selected && (limiter.enable || is_automatic)
    };
    [
        ("FrameLimiterSupported", u32::from(is_supported)),
        ("FrameLimiterEnabled", u32::from(is_supported && is_enabled)),
        (
            "VirtualDisplayFrameLimiterEnabled",
            u32::from(is_supported && limits_virtual_displays && (cfg!(windows) || is_selected)),
        ),
        (
            "FrameLimiterFpsLimitMilliHz",
            if is_supported {
                limiter.fps_limit_millihz
            } else {
                0
            },
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.into()))
    .collect()
}
