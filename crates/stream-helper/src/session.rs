use std::ffi::{CStr, CString, VaList, c_char, c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

use gamestream::http::{HttpError, LaunchRequest, NvHttp};
use moonlight_common::*;
use sdl3_sys::everything::*;

use crate::audio;
use crate::config::*;
use crate::contract::{self, Event, emit};
use crate::display;
use crate::input::{Input, gamepad, is_running_desktop_environment};
use crate::network::{self, Reachability, WATCH_NETWORK_PATH};
use crate::video::decode::{self, Availability};
use crate::video::present::Presenter;

#[repr(i32)]
pub enum UserEvent {
    /// data1: a `Box<serde_json::Map>`
    AppWindowCommand,
    NetworkPathChanged,
    /// data1: non-null when the stream reconnected
    Reconnected,
    FlushWindowEventBarrier,
    /// data1: a `Box<input::InputEvent>`
    Input,
    ToggleFullscreen,
}

pub fn push_user_event(code: UserEvent, data: *mut c_void) -> bool {
    let mut event: SDL_Event = unsafe { std::mem::zeroed() };
    event.user.r#type = SDL_EVENT_USER.0;
    event.user.code = code as i32;
    event.user.data1 = data;
    unsafe { SDL_PushEvent(&mut event) }
}

pub fn request_quit() {
    let mut event: SDL_Event = unsafe { std::mem::zeroed() };
    event.r#type = SDL_EVENT_QUIT.0;
    unsafe { SDL_PushEvent(&mut event) };
}

#[cfg(unix)]
fn get_termination_signals() -> libc::sigset_t {
    unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::sigaddset(&mut signals, libc::SIGINT);
        signals
    }
}

/// Must run before any thread starts: threads inherit the mask, and the
/// signals then wait for `watch_termination_signals`
#[cfg(unix)]
pub fn block_termination_signals() {
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &get_termination_signals(), null_mut()) };
}

// SIGTERM (the launcher) and SIGINT end the stream like closing the window
#[cfg(unix)]
fn watch_termination_signals() {
    std::thread::spawn(|| {
        let signals = get_termination_signals();
        loop {
            let mut signal = 0;
            if unsafe { libc::sigwait(&signals, &mut signal) } == 0 {
                info!("Received signal {signal}");
                request_quit();
            }
        }
    });
}

pub fn get_sdl_error() -> String {
    unsafe { CStr::from_ptr(SDL_GetError()) }.to_string_lossy().into_owned()
}

static PORT_TEST_RESULT: AtomicI32 = AtomicI32::new(0);
// Failure prior to streaming is unexpected
static UNEXPECTED_TERMINATION: AtomicBool = AtomicBool::new(true);
static CONNECTION_WARNINGS: AtomicBool = AtomicBool::new(true);
static STREAM_BITRATE: AtomicI32 = AtomicI32::new(0);
static NETWORK_PATH_CHANGED: AtomicBool = AtomicBool::new(false);
/// The user asked to quit the host app along with the stream
pub static QUIT_APP_REQUESTED: AtomicBool = AtomicBool::new(false);

struct VideoFormats(Vec<c_int>);

impl VideoFormats {
    fn get_mask(&self) -> c_int {
        self.0.iter().fold(0, |mask, f| mask | f)
    }

    fn get_first(&self) -> c_int {
        self.0.first().copied().unwrap_or(0)
    }

    fn remove_by_mask(&mut self, mask: c_int) {
        self.0.retain(|f| f & mask == 0);
    }

    fn deprioritize_by_mask(&mut self, mask: c_int) {
        let (kept, moved): (Vec<_>, Vec<_>) = self.0.iter().partition(|&&f| f & mask == 0);
        self.0 = kept.into_iter().chain(moved).collect();
    }

    fn mask_by_server_codec_modes(&self, server_codec_modes: c_int) -> c_int {
        let mapping = [
            (SCM_H264, VIDEO_FORMAT_H264),
            (SCM_H264_HIGH8_444, VIDEO_FORMAT_H264_HIGH8_444),
            (SCM_HEVC, VIDEO_FORMAT_H265),
            (SCM_HEVC_MAIN10, VIDEO_FORMAT_H265_MAIN10),
            (SCM_HEVC_REXT8_444, VIDEO_FORMAT_H265_REXT8_444),
            (SCM_HEVC_REXT10_444, VIDEO_FORMAT_H265_REXT10_444),
            (SCM_AV1_MAIN8, VIDEO_FORMAT_AV1_MAIN8),
            (SCM_AV1_MAIN10, VIDEO_FORMAT_AV1_MAIN10),
            (SCM_AV1_HIGH8_444, VIDEO_FORMAT_AV1_HIGH8_444),
            (SCM_AV1_HIGH10_444, VIDEO_FORMAT_AV1_HIGH10_444),
            (SCM_PYROWAVE, VIDEO_FORMAT_PYROWAVE),
            (SCM_PYROWAVE_444, VIDEO_FORMAT_PYROWAVE_444),
            (SCM_PYROWAVE_HDR10, VIDEO_FORMAT_PYROWAVE_HDR10),
            (SCM_PYROWAVE_HDR10_444, VIDEO_FORMAT_PYROWAVE_HDR10_444),
        ];
        let mask = mapping.iter().filter(|(scm, _)| server_codec_modes & scm != 0).fold(0, |mask, (_, f)| mask | f);
        self.get_mask() & mask
    }
}

struct Session {
    config: HelperConfig,
    http: NvHttp,
    stream_config: StreamConfiguration,
    formats: VideoFormats,
    warnings: Vec<String>,
    full_screen: bool,
    /// Full screen switches the display mode rather than covering the desktop
    exclusive_full_screen: bool,
    video_callbacks: DecoderRendererCallbacks,
    audio_callbacks: AudioRendererCallbacks,
    timers: Vec<SDL_TimerID>,
}

pub fn run(config: HelperConfig, http: NvHttp) {
    let window_mode = config.settings.window_mode;
    let mut session = Session {
        full_screen: window_mode != WM_WINDOWED,
        // Real fullscreen on a slow GPU lets the display assist with the video scaling work
        exclusive_full_screen: if window_mode == WM_WINDOWED && display::is_gpu_slow() {
            true
        } else if window_mode != WM_FULLSCREEN && is_running_desktop_environment() {
            false
        } else {
            // Modesetting on modern macOS leads to hangs and deadlocks (moonlight-qt
            // issues 973, 999, 1211, 1218), so only I_WANT_BUGGY_FULLSCREEN asks for it
            !cfg!(target_os = "macos") || wants_buggy_fullscreen()
        },
        config,
        http,
        stream_config: unsafe { std::mem::zeroed() },
        formats: VideoFormats(Vec::new()),
        warnings: Vec::new(),
        video_callbacks: unsafe { std::mem::zeroed() },
        audio_callbacks: unsafe { std::mem::zeroed() },
        timers: Vec::new(),
    };
    if !session.initialize() {
        emit(Event::SessionFinished { port_test_result: 0 });
        return;
    }
    emit(Event::Warnings { warnings: std::mem::take(&mut session.warnings) });
    session.start();
}

fn wants_buggy_fullscreen() -> bool {
    std::env::var("I_WANT_BUGGY_FULLSCREEN").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(0) != 0
}

fn has_fast_aes() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    return std::arch::is_x86_feature_detected!("aes");
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("aes");
    #[allow(unreachable_code)]
    false
}

impl Session {
    fn add_launch_warning(&mut self, text: &str) {
        if self.config.settings.configuration_warnings {
            self.warnings.push(text.into());
        }
    }

    fn get_availability(&self, video_format: c_int) -> Availability {
        let sc = &self.stream_config;
        decode::get_availability(self.config.settings.video_decoder_selection, video_format, sc.width, sc.height, sc.fps)
    }

    fn initialize(&mut self) -> bool {
        #[cfg(target_os = "macos")]
        if !wants_buggy_fullscreen() {
            // "Fullscreen" uses the macOS full-screen API (its own Space);
            // "Borderless" covers the screen on the current Space
            let spaces = if self.config.settings.window_mode == WM_FULLSCREEN { c"1" } else { c"0" };
            unsafe { SDL_SetHint(SDL_HINT_VIDEO_MAC_FULLSCREEN_SPACES, spaces.as_ptr()) };
        }

        unsafe {
            // Allow the display to sleep by default. We will manually use SDL_DisableScreenSaver()
            // and SDL_EnableScreenSaver() when appropriate. This hint must be set before
            // initializing the SDL video subsystem to have any effect.
            SDL_SetHint(SDL_HINT_VIDEO_ALLOW_SCREENSAVER, c"1".as_ptr());
            // Disable minimize on focus loss by default. Users seem to want this off by default.
            SDL_SetHint(SDL_HINT_VIDEO_MINIMIZE_ON_FOCUS_LOSS, c"0".as_ptr());
            // Avoid the default behavior of changing the timer resolution to 1 ms.
            // We will set it manually when we start streaming.
            SDL_SetHint(SDL_HINT_TIMER_RESOLUTION, c"0".as_ptr());
            // SDL uses it for the screensaver inhibitor
            SDL_SetHint(SDL_HINT_APP_NAME, c"Moonlight".as_ptr());
            // The launcher's, so that desktops show its name and icon
            SDL_SetHint(SDL_HINT_APP_ID, c"com.sloplight.moonlight".as_ptr());
            // SDL locks a hidden cursor for apps that warp it, which breaks seamless mouse mode
            SDL_SetHint(SDL_HINT_MOUSE_EMULATE_WARP_WITH_RELATIVE, c"0".as_ptr());
            SDL_SetHint(SDL_HINT_VIDEO_WAYLAND_MODE_SCALING, c"aspect".as_ptr());
        }

        if !unsafe { SDL_InitSubSystem(SDL_INIT_VIDEO) } {
            error!("SDL_InitSubSystem(SDL_INIT_VIDEO) failed: {}", get_sdl_error());
            return false;
        }

        let (s, host) = (&self.config.settings, &self.config.host);
        let sc = &mut self.stream_config;
        unsafe { LiInitializeStreamConfiguration(sc) };
        sc.width = s.width;
        sc.height = s.height;
        info!("Server GPU: {}", host.gpu_model);
        info!("Server GFE version: {}", host.gfe_version);
        sc.fps = s.fps;
        sc.bitrate = s.bitrate_kbps;
        // Opt-in to all encryption features if we detect that the platform
        // has AES cryptography acceleration instructions and more than 2 cores.
        sc.encryption_flags =
            if has_fast_aes() && unsafe { SDL_GetNumLogicalCPUCores() } > 2 { ENCFLG_ALL } else { ENCFLG_AUDIO };
        info!("Video bitrate: {} kbps", sc.bitrate);

        let mut key = [0u8; 16];
        let mut iv = [0u8; 4];
        if getrandom::getrandom(&mut key).and_then(|_| getrandom::getrandom(&mut iv)).is_err() {
            error!("Unable to generate the remote input key");
            unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO) };
            return false;
        }
        sc.remote_input_aes_key = key.map(|b| b as c_char);
        // Only the first 4 bytes are populated in the RI key IV
        sc.remote_input_aes_iv[..4].copy_from_slice(&iv.map(|b| b as c_char));

        sc.audio_configuration = match s.audio_config {
            AC_51_SURROUND => AUDIO_CONFIGURATION_51_SURROUND,
            AC_71_SURROUND => AUDIO_CONFIGURATION_71_SURROUND,
            _ => AUDIO_CONFIGURATION_STEREO,
        };
        info!("Audio channel count: {}", get_channel_count_from_audio_configuration(sc.audio_configuration));
        info!("Audio channel mask: {:X}", get_channel_mask_from_audio_configuration(sc.audio_configuration));

        // Start with all codecs and profiles in priority order
        self.formats = VideoFormats(vec![
            VIDEO_FORMAT_AV1_HIGH10_444,
            VIDEO_FORMAT_AV1_MAIN10,
            VIDEO_FORMAT_H265_REXT10_444,
            VIDEO_FORMAT_H265_MAIN10,
            VIDEO_FORMAT_AV1_HIGH8_444,
            VIDEO_FORMAT_AV1_MAIN8,
            VIDEO_FORMAT_H265_REXT8_444,
            VIDEO_FORMAT_H265,
            VIDEO_FORMAT_H264_HIGH8_444,
            VIDEO_FORMAT_H264,
        ]);
        match s.video_codec_config {
            VCC_AUTO => self.prioritize_decodable_formats(),
            VCC_FORCE_H264 => self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_H264),
            VCC_FORCE_HEVC | VCC_FORCE_HEVC_HDR_DEPRECATED => self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_H265),
            // We'll try to fall back to HEVC first if AV1 fails. We'd rather not fall back
            // straight to H.264 if the user asked for AV1 and the host doesn't support it.
            VCC_FORCE_AV1 => self.formats.remove_by_mask(!(VIDEO_FORMAT_MASK_AV1 | VIDEO_FORMAT_MASK_H265)),
            VCC_FORCE_PYROWAVE => {
                // HEVC remains for hosts without PyroWave
                self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_H265);
                #[cfg(target_os = "macos")]
                self.formats.0.insert(0, VIDEO_FORMAT_PYROWAVE);
            }
            _ => {}
        }

        let s = &self.config.settings;
        // NB: Since deprioritization puts codecs in reverse order (at the bottom of the list),
        // we want to deprioritize for the most critical attributes last to ensure they are the
        // lowest priority codecs during server negotiation. Here we do that with YUV 4:4:4 and
        // HDR to ensure we never pick a codec profile that doesn't meet the user's requirement
        // if we can avoid it.
        if !s.enable_yuv444 {
            self.formats.remove_by_mask(VIDEO_FORMAT_MASK_YUV444);
        } else {
            self.formats.deprioritize_by_mask(!VIDEO_FORMAT_MASK_YUV444);
        }
        if !s.enable_hdr {
            self.formats.remove_by_mask(VIDEO_FORMAT_MASK_10BIT);
        } else {
            self.formats.deprioritize_by_mask(!VIDEO_FORMAT_MASK_10BIT);
        }

        if !self.validate_launch() {
            unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO) };
            return false;
        }

        // Video format is now locked in
        let format = self.formats.get_first();
        self.stream_config.supported_video_formats = format;
        let sc = &self.stream_config;
        let Some(properties) = decode::get_decoder_properties(&self.config.settings, format, sc.width, sc.height, sc.fps) else {
            unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO) };
            return false;
        };
        self.video_callbacks = decode::create_callbacks(properties.capabilities);
        self.audio_callbacks = audio::create_callbacks();
        self.stream_config.color_space = properties.color_space;
        self.stream_config.color_range = properties.color_range;
        true
    }

    // Codecs are checked in order of ascending decode complexity to ensure
    // the deprioritized list prefers lighter codecs for software decoding
    fn prioritize_decodable_formats(&mut self) {
        let s = &self.config.settings;
        let (hdr, yuv444) = (s.enable_hdr, s.enable_yuv444);
        let mut hevc = self.get_availability(match (yuv444, hdr) {
            (true, true) => VIDEO_FORMAT_H265_REXT10_444,
            (true, false) => VIDEO_FORMAT_H265_REXT8_444,
            (false, true) => VIDEO_FORMAT_H265_MAIN10,
            (false, false) => VIDEO_FORMAT_H265,
        });
        if hevc == Availability::None && hdr {
            self.formats.remove_by_mask(VIDEO_FORMAT_MASK_H265 & VIDEO_FORMAT_MASK_10BIT);
            let av1 = self.get_availability(if yuv444 { VIDEO_FORMAT_AV1_HIGH10_444 } else { VIDEO_FORMAT_AV1_MAIN10 });
            if av1 == Availability::None {
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_AV1 & VIDEO_FORMAT_MASK_10BIT);
                // There are no available 10-bit profiles, so reprobe for 8-bit HEVC
                // and we'll proceed as normal for an SDR streaming scenario.
                hevc = self.get_availability(if yuv444 { VIDEO_FORMAT_H265_REXT8_444 } else { VIDEO_FORMAT_H265 });
            }
        }

        if hevc != Availability::Hardware {
            // Deprioritize HEVC unless the user forced software decoding and enabled HDR.
            // We need HEVC in that case because we cannot support 10-bit content with H.264,
            // which would ordinarily be prioritized for software decoding performance.
            if s.video_decoder_selection != VDS_FORCE_SOFTWARE || !hdr {
                self.formats.deprioritize_by_mask(VIDEO_FORMAT_MASK_H265);
            }
        }

        // Deprioritize AV1 unless we can't hardware decode HEVC, and have HDR enabled
        // or we're on Windows or a non-x86 Linux/BSD: some Windows systems have HEVC
        // disabled in firmware yet decode AV1 in hardware, and some embedded Linux
        // platforms decode H.264 and AV1 but not HEVC. We want to keep AV1 at the top
        // of the list for HDR with software decoding because dav1d is higher
        // performance than FFmpeg's HEVC software decoder.
        let skip_av1_probe = cfg!(not(windows))
            && (cfg!(target_os = "macos") || !cfg!(unix) || cfg!(any(target_arch = "x86", target_arch = "x86_64")));
        if hevc == Availability::Hardware || (skip_av1_probe && !hdr) {
            self.formats.deprioritize_by_mask(VIDEO_FORMAT_MASK_AV1);
        } else if !hdr
            && self.get_availability(if yuv444 { VIDEO_FORMAT_AV1_HIGH8_444 } else { VIDEO_FORMAT_AV1_MAIN8 }) != Availability::Hardware
        {
            self.formats.deprioritize_by_mask(VIDEO_FORMAT_MASK_AV1);
        }

        // Prior to GFE 3.11, GFE did not allow us to constrain the number of reference
        // frames, so we have to fixup the SPS to allow decoding via VideoToolbox on macOS.
        // Since we don't have fixup code for HEVC, just avoid it if GFE is too old.
        if cfg!(target_os = "macos") {
            let gfe: Vec<i32> = match self.config.host.gfe_version.as_str() {
                "" => Vec::new(),
                v => v.split('.').map(|p| p.parse().unwrap_or(0)).collect(),
            };
            let (major, minor) = (gfe.first().copied().unwrap_or(0), gfe.get(1).copied().unwrap_or(0));
            if major < 3 || (major == 3 && minor < 11) {
                warn!("Disabling HEVC on macOS due to old GFE version");
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_H265);
            }
        }
    }

    fn validate_launch(&mut self) -> bool {
        let (vcc, vds) = (self.config.settings.video_codec_config, self.config.settings.video_decoder_selection);
        let (hdr, yuv444) = (self.config.settings.enable_hdr, self.config.settings.enable_yuv444);
        let scm = self.config.host.server_codec_mode_support;

        if self.config.settings.absolute_mouse_mode {
            self.add_launch_warning("Your selection to enable remote desktop mouse mode may cause problems in games.");
        }
        if vds == VDS_FORCE_SOFTWARE {
            self.add_launch_warning("Your settings selection to force software decoding may cause poor streaming performance.");
        }

        if self.formats.get_mask() & VIDEO_FORMAT_MASK_PYROWAVE != 0 && scm & SCM_PYROWAVE == 0 {
            self.add_launch_warning("Your host software or GPU doesn't support encoding PyroWave.");
            self.formats.remove_by_mask(VIDEO_FORMAT_MASK_PYROWAVE);
        }

        if self.formats.get_mask() & VIDEO_FORMAT_MASK_AV1 != 0 {
            if self.formats.mask_by_server_codec_modes(scm & SCM_MASK_AV1) == 0 {
                if vcc == VCC_FORCE_AV1 {
                    self.add_launch_warning("Your host software or GPU doesn't support encoding AV1.");
                }
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_AV1);
            } else {
                if !hdr && vds == VDS_AUTO && vcc != VCC_AUTO && self.get_availability(VIDEO_FORMAT_AV1_MAIN8) != Availability::Hardware {
                    self.add_launch_warning(
                        "Using software decoding due to your selection to force AV1 without GPU support. This may cause poor streaming performance.",
                    );
                }
                if vcc == VCC_FORCE_AV1 {
                    self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_AV1);
                }
            }
        }

        if self.formats.get_mask() & VIDEO_FORMAT_MASK_H265 != 0 {
            if self.config.host.max_luma_pixels_hevc == 0 {
                if vcc == VCC_FORCE_HEVC {
                    self.add_launch_warning("Your host PC doesn't support encoding HEVC.");
                }
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_H265);
            } else {
                if !hdr && vds == VDS_AUTO && vcc != VCC_AUTO && self.get_availability(VIDEO_FORMAT_H265) != Availability::Hardware {
                    self.add_launch_warning(
                        "Using software decoding due to your selection to force HEVC without GPU support. This may cause poor streaming performance.",
                    );
                }
                if vcc == VCC_FORCE_HEVC {
                    self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_H265);
                }
            }
        }

        if self.formats.get_mask() & !VIDEO_FORMAT_MASK_H264 == 0
            && vds == VDS_AUTO
            && self.get_availability(VIDEO_FORMAT_H264) != Availability::Hardware
        {
            if vcc == VCC_FORCE_H264 {
                self.add_launch_warning(
                    "Using software decoding due to your selection to force H.264 without GPU support. This may cause poor streaming performance.",
                );
            } else if self.config.host.max_luma_pixels_hevc == 0 && self.get_availability(VIDEO_FORMAT_H265) == Availability::Hardware {
                self.add_launch_warning("Your host PC and client PC don't support the same video codecs. This may cause poor streaming performance.");
            } else {
                self.add_launch_warning("Your client GPU doesn't support H.264 decoding. This may cause poor streaming performance.");
            }
        }

        if hdr {
            if vcc == VCC_FORCE_H264 {
                self.add_launch_warning("HDR is not supported using the H.264 codec.");
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_10BIT);
            } else if self.formats.get_mask() & VIDEO_FORMAT_MASK_10BIT == 0 {
                self.add_launch_warning("This PC's GPU doesn't support 10-bit HEVC or AV1 decoding for HDR streaming.");
            } else if self.formats.mask_by_server_codec_modes(scm & SCM_MASK_10BIT) == 0 {
                self.add_launch_warning("Your host PC doesn't support HDR streaming.");
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_10BIT);
            } else if vcc != VCC_AUTO {
                let mut warned_software = false;
                for (scm_bit, format, codec) in
                    [(SCM_AV1_MAIN10, VIDEO_FORMAT_AV1_MAIN10, "AV1"), (SCM_HEVC_MAIN10, VIDEO_FORMAT_H265_MAIN10, "HEVC")]
                {
                    if self.formats.mask_by_server_codec_modes(scm & scm_bit) == 0 {
                        continue;
                    }
                    match self.get_availability(format) {
                        Availability::None => {
                            self.add_launch_warning(&format!("This PC's GPU doesn't support {codec} Main10 decoding for HDR streaming."));
                            self.formats.remove_by_mask(format);
                        }
                        Availability::Software if vds != VDS_FORCE_SOFTWARE && !warned_software => {
                            self.add_launch_warning(
                                "Using software decoding due to your selection to force HDR without GPU support. This may cause poor streaming performance.",
                            );
                            warned_software = true;
                        }
                        _ => {}
                    }
                }
            }

            // Check for compatibility between server and client codecs
            if self.formats.get_mask() & VIDEO_FORMAT_MASK_10BIT != 0
                && self.formats.mask_by_server_codec_modes(scm) & VIDEO_FORMAT_MASK_10BIT == 0
            {
                self.add_launch_warning("Your host PC and client PC don't support the same HDR video codecs.");
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_10BIT);
            }
        }

        if yuv444 {
            if scm & SCM_MASK_YUV444 == 0 {
                self.add_launch_warning("Your host PC doesn't support YUV 4:4:4 streaming.");
                self.formats.remove_by_mask(VIDEO_FORMAT_MASK_YUV444);
            } else {
                self.formats.remove_by_mask(!self.formats.mask_by_server_codec_modes(scm));
                if !self.formats.0.is_empty() && self.formats.get_first() & VIDEO_FORMAT_MASK_YUV444 == 0 {
                    self.add_launch_warning("Your host PC doesn't support YUV 4:4:4 streaming for selected video codec.");
                } else if vds != VDS_FORCE_SOFTWARE {
                    while !self.formats.0.is_empty()
                        && self.formats.get_first() & VIDEO_FORMAT_MASK_YUV444 != 0
                        && self.get_availability(self.formats.get_first()) != Availability::Hardware
                    {
                        if vds == VDS_FORCE_HARDWARE {
                            self.formats.0.remove(0);
                        } else {
                            self.add_launch_warning(
                                "Using software decoding due to your selection to force YUV 4:4:4 without GPU support. This may cause poor streaming performance.",
                            );
                            break;
                        }
                    }
                    if !self.formats.0.is_empty() && self.formats.get_first() & VIDEO_FORMAT_MASK_YUV444 == 0 {
                        self.add_launch_warning("This PC's GPU doesn't support YUV 4:4:4 decoding for selected video codec.");
                    }
                }
            }
        }

        if self.stream_config.width >= 3840 {
            // Only allow 4K on GFE 3.x+
            let gfe = &self.config.host.gfe_version;
            if gfe.is_empty() || gfe.starts_with("2.") {
                self.add_launch_warning("GeForce Experience 3.0 or higher is required for 4K streaming.");
                self.stream_config.width = 1920;
                self.stream_config.height = 1080;
            }
        }

        // Test if audio works at the specified audio configuration
        let mut audio_works = audio::test_audio(self.stream_config.audio_configuration);
        // Gracefully degrade to stereo if surround sound doesn't work
        if !audio_works && get_channel_count_from_audio_configuration(self.stream_config.audio_configuration) > 2 {
            audio_works = audio::test_audio(AUDIO_CONFIGURATION_STEREO);
            if audio_works {
                self.stream_config.audio_configuration = AUDIO_CONFIGURATION_STEREO;
                self.add_launch_warning("Your selected surround sound setting is not supported by the current audio device.");
            }
        }
        if !audio_works {
            self.add_launch_warning("Failed to open audio device. Audio will be unavailable during this session.");
        }

        if !gamepad::get_unmapped_gamepads().is_empty() {
            self.add_launch_warning("An attached gamepad has no mapping and won't be usable. Visit the Moonlight help to resolve this.");
        }

        // If we removed all codecs with the checks above, use H.264 as the codec of last resort.
        if self.formats.0.is_empty() {
            self.formats.0.push(VIDEO_FORMAT_H264);
        }

        // NVENC will fail to initialize when any dimension exceeds 4096 using:
        // - H.264 on all versions of NVENC
        // - HEVC prior to Pascal
        //
        // However, if we aren't using Nvidia hosting software, don't assume anything about
        // encoding capabilities by using HEVC Main 10 support. It will likely be wrong.
        let sc = &self.stream_config;
        if (sc.width > 4096 || sc.height > 4096) && self.config.host.is_nvidia_server_software {
            // Pascal added support for 8K HEVC encoding support. Maxwell 2 could encode HEVC but only up to 4K.
            // We can't directly identify Pascal, but we can look for HEVC Main10 which was added in the same generation.
            if self.config.host.max_luma_pixels_hevc == 0 || scm & SCM_HEVC_MAIN10 == 0 {
                emit(Event::LaunchError { text: "Your host PC's GPU doesn't support streaming video resolutions over 4K.".into() });
                return false;
            } else if self.formats.get_mask() & !VIDEO_FORMAT_MASK_H264 == 0 {
                emit(Event::LaunchError { text: "Video resolutions over 4K are not supported by the H.264 codec.".into() });
                return false;
            }
        }

        if vds == VDS_FORCE_HARDWARE
            && self.formats.get_mask() & VIDEO_FORMAT_MASK_10BIT == 0
            && self.get_availability(self.formats.get_first()) != Availability::Hardware
        {
            let text = if vcc == VCC_AUTO {
                "Your selection to force hardware decoding cannot be satisfied due to missing hardware decoding support on this PC's GPU."
            } else {
                "Your codec selection and force hardware decoding setting are not compatible. This PC's GPU lacks support for decoding your chosen codec."
            };
            emit(Event::LaunchError { text: text.into() });
            return false;
        }
        true
    }

    fn start(mut self) {
        gamepad::init_subsystems(&self.config.settings);
        CONNECTION_WARNINGS.store(self.config.settings.connection_warnings, Ordering::Relaxed);
        if self.config.app_window.is_some() {
            contract::start_stdin_command_reader();
        }
        #[cfg(unix)]
        watch_termination_signals();

        // macOS wants the main thread to keep handling window server events while we connect
        let connected = std::thread::scope(|scope| {
            let main = std::thread::current();
            let session = &self;
            let connection = std::thread::Builder::new()
                .name("Async Conn Start".into())
                .spawn_scoped(scope, move || {
                    let connected = session.connect(session.config.host.current_game_id != 0);
                    main.unpark();
                    connected
                })
                .expect("spawning the connection thread");
            while !connection.is_finished() {
                unsafe { SDL_PumpEvents() };
                std::thread::park_timeout(Duration::from_millis(10));
            }
            connection.join().unwrap_or(false)
        });

        if connected {
            self.start_test_timers();
            self.stream();
        }
        for timer in self.timers.drain(..) {
            unsafe { SDL_RemoveTimer(timer) };
        }
        decode::destroy_decoder();
        unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO | SDL_INIT_GAMEPAD | SDL_INIT_JOYSTICK) };

        // Only quit the running app if our session terminated gracefully
        let network_path_changed = NETWORK_PATH_CHANGED.load(Ordering::Relaxed);
        let quit_app =
            !UNEXPECTED_TERMINATION.load(Ordering::Relaxed) && !network_path_changed
            && (self.config.settings.quit_app_after || QUIT_APP_REQUESTED.load(Ordering::Relaxed));
        let finish = || {
            if network_path_changed {
                emit(Event::NetworkPathChanged);
            }
            emit(Event::SessionFinished { port_test_result: PORT_TEST_RESULT.load(Ordering::Relaxed) });
        };
        if quit_app {
            emit(Event::QuitStarting);
        } else {
            finish();
        }
        LiStopConnection();
        // Perform a best-effort app quit; gamestream logs why it failed
        if quit_app {
            let _ = self.http.quit_app(false);
            finish();
        }
    }

    // Called on a thread other than the main one
    fn connect(&self, resume: bool) -> bool {
        let (host, s) = (&self.config.host, &self.config.settings);
        let mut sc = self.stream_config;
        let desk = self.config.app_window.is_some();
        let request = LaunchRequest {
            app_id: self.config.app.id,
            app_uuid: self.config.app.uuid.clone(),
            width: sc.width,
            height: sc.height,
            fps: sc.fps,
            fractional_fps: s.fractional_fps,
            // Always send SOPS to Sunshine because we may repurpose the option to control
            // whether the display mode is adjusted. GFE sets all settings to 720p60 if it
            // doesn't recognize the resolution, and the helper doesn't know GFE's modes.
            sops: !host.is_nvidia_server_software,
            remote_input_key: sc.remote_input_aes_key.map(|b| b as u8),
            remote_input_iv: sc.remote_input_aes_iv.map(|b| b as u8),
            hdr: sc.supported_video_formats & VIDEO_FORMAT_MASK_10BIT != 0,
            local_audio: s.play_audio_on_host,
            surround_audio_info: get_surround_audio_info_from_audio_configuration(sc.audio_configuration),
            gamepad_mask: gamepad::get_attached_gamepad_mask(s.multi_controller),
            persist_gamepads: !s.multi_controller,
            virtual_display: s.use_virtual_display,
            scale_factor: s.resolution_scale_factor,
            vrr: s.vrr_capture,
            hide_cursor: s.hide_host_cursor || desk,
            desk,
            efficient: s.app_window_efficient_encoding,
            quiet_idle: s.app_window_quiet_idle,
            core_query: unsafe { CStr::from_ptr(LiGetLaunchUrlQueryParameters()) }.to_string_lossy().into_owned(),
        };
        let mut attempt = 0;
        let session_url = loop {
            match self.http.start_app(resume, &request) {
                Ok(url) => break url.unwrap_or_default(),
                // The host admits one launch/resume at a time and answers 503 while
                // another is being set up. App-window sessions are routinely started
                // in bursts (several windows, dialogs), so wait our turn.
                Err(e) if desk && attempt < 40 && e.is_service_unavailable() => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => {
                    let text = match e {
                        HttpError::Status { code, message } => format!("Host returned error: {message} (Error {code})"),
                        HttpError::CertMismatch => "Host returned error: Server certificate mismatch (Error 401)".into(),
                        // QNetworkReply::TimeoutError
                        HttpError::Timeout { .. } => format!("{e} (Error 4)"),
                        e => e.to_string(),
                    };
                    emit(Event::LaunchError { text });
                    return false;
                }
            }
        };

        let to_c_string = |s: &str| CString::new(s).unwrap_or_default();
        let (address, app_version, gfe_version, session_url) =
            (to_c_string(&host.address), to_c_string(&host.app_version), to_c_string(&host.gfe_version), to_c_string(&session_url));
        let mut server_info: ServerInformation = unsafe { std::mem::zeroed() };
        unsafe { LiInitializeServerInformation(&mut server_info) };
        server_info.address = address.as_ptr();
        server_info.server_info_app_version = app_version.as_ptr();
        // Older GFE versions didn't have this field
        if !host.gfe_version.is_empty() {
            server_info.server_info_gfe_version = gfe_version.as_ptr();
        }
        // Older GFE and Sunshine versions didn't have this field
        if !session_url.is_empty() {
            server_info.rtsp_session_url = session_url.as_ptr();
        }
        server_info.server_codec_mode_support = host.server_codec_mode_support;

        if s.packet_size != 0 {
            // Override default packet size and remote streaming detection
            // NB: Using STREAM_CFG_AUTO will cap our packet size at 1024 for remote hosts.
            sc.streaming_remotely = STREAM_CFG_LOCAL;
            sc.packet_size = s.packet_size;
            warn!("Using custom packet size: {} bytes", s.packet_size);
        } else {
            // Use 1392 byte video packets by default
            sc.packet_size = 1392;
            match network::get_reachability(&host.address, host.port) {
                // This address is on-link, so treat it as a local address
                // even if it's not in RFC 1918 space or it's an IPv6 address.
                Reachability::Lan => sc.streaming_remotely = STREAM_CFG_LOCAL,
                // It looks like our route to this PC is over a VPN, so cap at 1024 bytes.
                // Treat it as remote even if the target address is in RFC 1918 address space.
                Reachability::Vpn => {
                    sc.streaming_remotely = STREAM_CFG_REMOTE;
                    sc.packet_size = 1024;
                }
                // If we don't have reachability info, let moonlight-common decide.
                Reachability::Unknown => sc.streaming_remotely = STREAM_CFG_AUTO,
            }
        }

        // If the user has chosen YUV444 without adjusting the bitrate but the host doesn't
        // support YUV444 streaming, use the default non-444 bitrate for the stream instead.
        if s.enable_yuv444
            && sc.supported_video_formats & VIDEO_FORMAT_MASK_YUV444 == 0
            && sc.bitrate == get_default_bitrate(sc.width, sc.height, sc.fps, true)
        {
            sc.bitrate = get_default_bitrate(sc.width, sc.height, sc.fps, false);
        }
        STREAM_BITRATE.store(sc.bitrate, Ordering::Relaxed);

        #[cfg(target_os = "macos")]
        if sc.supported_video_formats & VIDEO_FORMAT_MASK_PYROWAVE != 0 {
            sc.pyrowave_link_mbps = crate::video::pyrowave::get_routed_wired_link_mbps(&host.address);
            sc.pyrowave_pace_mbps = sc.pyrowave_link_mbps * 95 / 100;
        }

        network::record_network_path(&host.address, host.port);

        let mut listener = create_listener_callbacks();
        // LiStartConnection() fills unset callbacks in place
        let (mut video, mut audio) = (self.video_callbacks, self.audio_callbacks);
        let err = unsafe {
            LiStartConnection(&mut server_info, &mut sc, &mut listener, &mut video, &mut audio, null_mut(), 0, null_mut(), 0)
        };
        if err != 0 {
            // The stage failure listener already reported why
            return false;
        }
        emit(Event::ConnectionStarted);
        true
    }

    fn start_test_timers(&mut self) {
        let (max_ms, input_ms) = (self.config.max_duration_ms, self.config.test_input_period_ms);
        if max_ms > 0 {
            self.timers.push(unsafe { SDL_AddTimer(max_ms.min(u32::MAX.into()) as u32, Some(end_stream_timer), null_mut()) });
        }
        // End-to-end input test: send a relative mouse move every N ms and report
        // the wall-clock send time so a host-side probe can measure input latency.
        if input_ms > 0 {
            self.timers.push(unsafe { SDL_AddTimer(input_ms.min(u32::MAX.into()) as u32, Some(send_test_input_timer), null_mut()) });
        }
    }

    fn create_window(&self, x: c_int, y: c_int, width: c_int, height: c_int) -> *mut SDL_Window {
        let mut flags = SDL_WINDOW_HIGH_PIXEL_DENSITY | SDL_WINDOW_RESIZABLE;
        if self.config.test_window.is_some() {
            flags |= SDL_WINDOW_ALWAYS_ON_TOP;
        }
        if self.config.app_window.is_some() {
            // The host window's own decorations are in the video; ours stay hidden.
            flags |= SDL_WINDOW_BORDERLESS;
        }
        // macOS features the app name in the menu bar and the document name in the title bar
        let title = if cfg!(target_os = "macos") {
            self.config.host.name.clone()
        } else {
            format!("{} - Moonlight", self.config.host.name)
        };
        let title = CString::new(title).unwrap_or_default();
        let create = |flags: SDL_WindowFlags| unsafe {
            let props = SDL_CreateProperties();
            SDL_SetStringProperty(props, SDL_PROP_WINDOW_CREATE_TITLE_STRING, title.as_ptr());
            SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_X_NUMBER, x as i64);
            SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_Y_NUMBER, y as i64);
            SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_WIDTH_NUMBER, width as i64);
            SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_HEIGHT_NUMBER, height as i64);
            SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_FLAGS_NUMBER, flags.0 as i64);
            let window = SDL_CreateWindowWithProperties(props);
            SDL_DestroyProperties(props);
            window
        };
        let platform_flags = if cfg!(target_os = "macos") { SDL_WINDOW_METAL } else { SDL_WINDOW_VULKAN };
        let mut window = create(flags | platform_flags);
        if window.is_null() {
            warn!("SDL_CreateWindow() failed with platform flags: {}", get_sdl_error());
            window = create(flags);
            if window.is_null() {
                error!("SDL_CreateWindow() failed: {}", get_sdl_error());
            }
        }
        window
    }

    fn update_optimal_window_display_mode(&self, window: *mut SDL_Window) {
        let sc = &self.stream_config;
        display::update_optimal_window_display_mode(window, self.exclusive_full_screen, (sc.width, sc.height), sc.fps);
    }

    fn set_full_screen(&self, window: *mut SDL_Window, full_screen: bool) {
        if !self.exclusive_full_screen && !unsafe { SDL_SetWindowFullscreenMode(window, null()) } {
            warn!("SDL_SetWindowFullscreenMode() failed: {}", get_sdl_error());
        }
        unsafe { SDL_SetWindowFullscreen(window, full_screen) };
    }

    fn toggle_full_screen(&self, window: *mut SDL_Window, presenter: &mut Option<Presenter>) {
        let full_screen = unsafe { SDL_GetWindowFlags(window) } & SDL_WINDOW_FULLSCREEN == SDL_WindowFlags(0);

        #[cfg(any(windows, target_os = "macos"))]
        {
            // Destroy the video decoder before toggling full-screen because D3D9 can try
            // to put the window back into full-screen before we've managed to destroy
            // the renderer. This leads to excessive flickering and can cause the window
            // decorations to get messed up as SDL and D3D9 fight over the window style.
            //
            // On Apple Silicon Macs, the AVSampleBufferDisplayLayer may cause WindowServer
            // to deadlock when transitioning out of fullscreen. Destroy the decoder before
            // exiting fullscreen as a workaround. See issue #973.
            presenter.take();

            // Fake that the renderer died to ensure it's re-created even if the window
            // size doesn't change when entering or leaving full-screen mode.
            let mut event: SDL_Event = unsafe { std::mem::zeroed() };
            event.r#type = SDL_EVENT_RENDER_DEVICE_RESET.0;
            unsafe { SDL_PushEvent(&mut event) };
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = presenter;

        self.set_full_screen(window, full_screen);

        // SDL on macOS has a bug that causes the window size to be reset to crazy
        // large dimensions when exiting out of true fullscreen mode. We can work
        // around the issue by manually resetting the position and size here.
        if cfg!(target_os = "macos") && !full_screen && self.exclusive_full_screen {
            let (x, y, width, height) = self.get_window_dimensions(Some(window));
            unsafe {
                SDL_SetWindowSize(window, width, height);
                SDL_SetWindowPosition(window, x, y);
            }
        }
    }

    fn stream(&mut self) {
        if self.config.settings.rich_presence {
            show_rich_presence(self.config.app.name.clone());
        }
        let (x, y, width, height) = self.get_window_dimensions(None);
        info!("Initial window dimensions: {width}x{height}");
        let window = self.create_window(x, y, width, height);
        if window.is_null() {
            return;
        }

        let settings = &self.config.settings;
        let mut input = Input::new(&self.config, self.http.clone(), self.stream_config.width, self.stream_config.height, window);

        // Update the window display mode based on our current monitor
        // for if/when we enter full-screen mode.
        self.update_optimal_window_display_mode(window);
        if self.full_screen {
            let spaces = unsafe { SDL_GetHint(SDL_HINT_VIDEO_MAC_FULLSCREEN_SPACES).as_ref() }
                .map_or("(null)".into(), |h| unsafe { CStr::from_ptr(h) }.to_string_lossy());
            // The SDL 2 fullscreen flags: SDL_WINDOW_FULLSCREEN and SDL_WINDOW_FULLSCREEN_DESKTOP
            let flag = if self.exclusive_full_screen { 0x1 } else { 0x1001 };
            let mode = if settings.window_mode == WM_FULLSCREEN { "fullscreen" } else { "borderless" };
            info!("Window mode: {mode} (SDL flag 0x{flag:x}, macOS Spaces {spaces})");
            self.set_full_screen(window, true);
        }

        // Disable the screen saver if requested
        if settings.keep_awake {
            unsafe { SDL_DisableScreenSaver() };
        }
        // Set timer resolution to 1 ms on Windows for greater
        // sleep precision and more accurate callback timing.
        unsafe { SDL_SetHint(SDL_HINT_TIMER_RESOLUTION, c"1".as_ptr()) };

        // Now that we're about to stream, any quit is expected unless it
        // comes from the connection termination callback
        UNEXPECTED_TERMINATION.store(false, Ordering::Relaxed);
        // Toggle the stats overlay if requested by the user
        crate::overlay::set_state(crate::overlay::OverlayType::Debug, settings.show_performance_overlay);
        std::thread::scope(|scope| self.run_event_loop(scope, window, &mut input));

        input.set_capture_active(false);
        unsafe {
            SDL_EnableScreenSaver();
            SDL_SetHint(SDL_HINT_TIMER_RESOLUTION, c"0".as_ptr());
        }
        // Raise any keys that are still down
        input.raise_all_keys();
        drop(input);
        // The decoder logs the stream's stats when it goes away
        decode::destroy_decoder();
        unsafe { SDL_DestroyWindow(window) };
    }

    fn create_presenter(&self, window: *mut SDL_Window) -> Option<Presenter> {
        // If the stream exceeds the display refresh rate (plus some slack),
        // forcefully disable V-sync to allow the stream to render faster
        // than the display.
        let mut vsync = self.config.settings.enable_vsync;
        if display::get_display_refresh_rate(window) + 5 < self.stream_config.fps {
            warn!("Disabling V-sync because refresh rate limit exceeded");
            vsync = false;
        }
        Presenter::new(window, vsync, &self.config.settings)
    }

    fn run_event_loop<'scope, 'env>(&'env self, scope: &'scope Scope<'scope, 'env>, window: *mut SDL_Window, input: &mut Input) {
        let settings = &self.config.settings;
        let app_window = self.config.app_window.is_some();
        // Desk mode: nothing is drawn in the SDL window; every desk window is a
        // Mac window of its own, fed by the layout poller. It ends after the
        // presenter (declared below, so dropped first).
        #[cfg(target_os = "macos")]
        let mut desk = self.config.app_window.as_ref().map(|config| {
            crate::app_window::Desk::begin(window, config, self.stream_config.width, self.stream_config.height, self.http.clone())
        });
        let mut presenter: Option<Presenter> = None;
        let mut current_display = unsafe { SDL_GetDisplayForWindow(window) };
        let mut flushing_window_events = 0;
        // Avoid capturing the mouse initially for windowed relative mode.
        // We still capture in windowed absolute mode because it doesn't
        // constrain the motion of the cursor. Capture only after the
        // renderer exists, it may recreate the window.
        let mut needs_capture = self.full_screen || settings.absolute_mouse_mode;
        let mut reconnect: Option<ScopedJoinHandle<'scope, ()>> = None;
        let mut events_deferred_by_reconnect: Vec<SDL_Event> = Vec::new();
        let mut recreation_needed = false;
        #[cfg(target_os = "macos")]
        let mut _connecting: Option<crate::connecting::Placeholder> = None;
        let mut path_watcher = None;
        if !app_window {
            WATCH_NETWORK_PATH.store(true, Ordering::Relaxed);
            path_watcher = network::start_network_path_watcher();
        }

        let mut event: SDL_Event = unsafe { std::mem::zeroed() };
        loop {
            if !unsafe { SDL_WaitEventTimeout(&mut event, 1000) } {
                continue;
            }
            let kind = SDL_EventType(unsafe { event.r#type });
            let is_window_event = (SDL_EVENT_WINDOW_FIRST.0..=SDL_EVENT_WINDOW_LAST.0).contains(&kind.0);
            if reconnect.is_some()
                && !is_window_event
                && !matches!(kind, SDL_EVENT_QUIT | SDL_EVENT_USER | SDL_EVENT_RENDER_DEVICE_RESET | SDL_EVENT_RENDER_DEVICE_LOST)
            {
                events_deferred_by_reconnect.push(event);
                continue;
            }
            let recreate = match kind {
                SDL_EVENT_QUIT => {
                    info!("Quit event received");
                    break;
                }
                SDL_EVENT_USER => {
                    match unsafe { event.user.code } {
                        c if c == UserEvent::AppWindowCommand as i32 => {
                            let cmd = unsafe { Box::from_raw(event.user.data1.cast::<serde_json::Map<String, serde_json::Value>>()) };
                            #[cfg(target_os = "macos")]
                            if let Some(desk) = &mut desk {
                                desk.handle_command(&cmd, input);
                            }
                            #[cfg(not(target_os = "macos"))]
                            drop(cmd);
                        }
                        c if c == UserEvent::NetworkPathChanged as i32 => {
                            network::stop_network_path_watcher(&mut path_watcher);
                            #[cfg(target_os = "macos")]
                            {
                                _connecting = crate::connecting::show(window);
                            }
                            recreation_needed = false;
                            if let Some(presenter) = &presenter {
                                presenter.set_stream_suspended(true);
                            }
                            reconnect = Some(scope.spawn(move || {
                                LiStopConnection();
                                let connected = self.connect(true);
                                push_user_event(UserEvent::Reconnected, if connected { NonNull::<c_void>::dangling().as_ptr() } else { null_mut() });
                            }));
                        }
                        c if c == UserEvent::Reconnected as i32 => {
                            if let Some(reconnect) = reconnect.take() {
                                let _ = reconnect.join();
                            }
                            network::finish_reconnect();
                            if unsafe { event.user.data1 }.is_null() {
                                // The launcher retries with a fresh address check
                                UNEXPECTED_TERMINATION.store(true, Ordering::Relaxed);
                                NETWORK_PATH_CHANGED.store(true, Ordering::Relaxed);
                                break;
                            }
                            #[cfg(target_os = "macos")]
                            {
                                _connecting = None;
                            }
                            path_watcher = network::start_network_path_watcher();
                            if recreation_needed || presenter.is_none() {
                                let mut reset: SDL_Event = unsafe { std::mem::zeroed() };
                                reset.r#type = SDL_EVENT_RENDER_DEVICE_RESET.0;
                                unsafe { SDL_PushEvent(&mut reset) };
                            } else if let Some(presenter) = &presenter {
                                presenter.set_stream_suspended(false);
                                LiRequestIdrFrame();
                            }
                            for mut deferred in events_deferred_by_reconnect.drain(..) {
                                unsafe { SDL_PushEvent(&mut deferred) };
                            }
                        }
                        c if c == UserEvent::FlushWindowEventBarrier as i32 => flushing_window_events -= 1,
                        c if c == UserEvent::ToggleFullscreen as i32 => {
                            self.toggle_full_screen(window, &mut presenter);
                            input.update_window_grabs();
                        }
                        c if c == UserEvent::Input as i32 => {
                            input.handle_input_event(*unsafe { Box::from_raw(event.user.data1.cast()) });
                        }
                        _ => {}
                    }
                    false
                }
                SDL_EVENT_RENDER_DEVICE_RESET | SDL_EVENT_RENDER_DEVICE_LOST => true,
                _ if is_window_event => {
                    match kind {
                        SDL_EVENT_WINDOW_CLOSE_REQUESTED if app_window => {
                            let mut close = serde_json::Map::new();
                            close.insert("kind".into(), "close".into());
                            emit(Event::AppWindow(close));
                        }
                        // The hidden key window has nothing to minimize
                        SDL_EVENT_WINDOW_MINIMIZED if app_window => unsafe {
                            SDL_RestoreWindow(window);
                        },
                        SDL_EVENT_WINDOW_FOCUS_LOST => {
                            if settings.mute_on_focus_loss {
                                audio::MUTED.store(true, Ordering::Relaxed);
                            }
                            input.notify_focus_lost();
                        }
                        SDL_EVENT_WINDOW_FOCUS_GAINED => {
                            if settings.mute_on_focus_loss {
                                audio::MUTED.store(false, Ordering::Relaxed);
                            }
                            input.notify_focus_gained();
                        }
                        _ => input.handle_event(&event),
                    }

                    let (data1, data2) = unsafe { (event.window.data1, event.window.data2) };
                    let affects_renderer = match kind {
                        SDL_EVENT_WINDOW_SHOWN => presenter.is_none(),
                        SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED | SDL_EVENT_WINDOW_DISPLAY_CHANGED => true,
                        _ => false,
                    };
                    // Minimizing on Windows resizes the window and moves it to -32000, -32000. A renderer
                    // recreated then can draw on the screen while the window is minimized.
                    let minimized = cfg!(windows) && unsafe { SDL_GetWindowFlags(window) } & SDL_WINDOW_MINIMIZED != 0;
                    if !affects_renderer || minimized {
                        false
                    } else if flushing_window_events > 0 {
                        // Ignore window events for renderer reset if flushing
                        info!("Dropping window event during flush: {} ({data1} {data2})", kind.0);
                        false
                    } else {
                        let new_display = unsafe { SDL_GetDisplayForWindow(window) };
                        let display_changed = new_display != current_display;
                        let get_rate = |display| unsafe { SDL_GetCurrentDisplayMode(display).as_ref() }.map(|m| m.refresh_rate.round() as i32);
                        let rate_changed =
                            display_changed && (get_rate(current_display).is_none() || get_rate(current_display) != get_rate(new_display));
                        let size = (kind == SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED).then_some((data1, data2));
                        // Allow the renderer to handle the change without being recreated
                        let handled = !rate_changed
                            && presenter.as_ref().is_some_and(|p| p.notify_window_changed(size, display_changed.then_some(new_display)));
                        if !handled {
                            info!("Recreating renderer for window event: {} ({data1} {data2})", kind.0);
                        } else if display_changed {
                            // NB: Avoid a useless modeset by only doing this if it changed.
                            current_display = new_display;
                            self.update_optimal_window_display_mode(window);
                        }
                        !handled
                    }
                }
                _ => {
                    input.handle_event(&event);
                    false
                }
            };
            if !recreate {
                continue;
            }

            if reconnect.is_some() {
                recreation_needed = true;
                continue;
            }
            if !is_window_event {
                warn!("Recreating renderer by internal request: {}", kind.0);
            }
            drop(presenter.take());

            // Insert a barrier to discard any additional window events
            // that could cause the renderer to be recreated again.
            // We don't use SDL_FlushEvent() here because it could cause
            // important events to be lost.
            unsafe { SDL_PumpEvents() };
            flushing_window_events += 1;
            push_user_event(UserEvent::FlushWindowEventBarrier, null_mut());

            // Update the window display mode based on our current monitor
            // NB: Avoid a useless modeset by only doing this if it changed.
            let display = unsafe { SDL_GetDisplayForWindow(window) };
            if display != current_display {
                current_display = display;
                self.update_optimal_window_display_mode(window);
            }

            // Now that the old renderer is dead, flush any events it may
            // have queued to reset itself (if this reset was the result
            // of device loss or an internal error).
            unsafe {
                SDL_PumpEvents();
                SDL_FlushEvent(SDL_EVENT_RENDER_DEVICE_RESET.0);
                SDL_FlushEvent(SDL_EVENT_RENDER_DEVICE_LOST.0);
            }

            presenter = self.create_presenter(window);
            if presenter.is_none() {
                error!("Failed to recreate decoder after reset");
                emit(Event::LaunchError {
                    text: "Unable to initialize video decoder. Please check your streaming settings and try again.".into(),
                });
                break;
            }
            if needs_capture {
                input.set_capture_active(true);
                needs_capture = false;
            }
            // Request an IDR frame to complete the reset
            LiRequestIdrFrame();
        }

        WATCH_NETWORK_PATH.store(false, Ordering::Relaxed);
        network::stop_network_path_watcher(&mut path_watcher);
        if let Some(reconnect) = reconnect.take() {
            LiInterruptConnection();
            let _ = reconnect.join();
        }
    }

    fn get_window_dimensions(&self, window: Option<*mut SDL_Window>) -> (c_int, c_int, c_int, c_int) {
        let (mut desired_width, mut desired_height) = (self.stream_config.width, self.stream_config.height);
        let mut display = unsafe { SDL_GetPrimaryDisplay() };
        if let Some(window) = window {
            display = unsafe { SDL_GetDisplayForWindow(window) };
        } else if let Some([ox, oy]) = self.config.display_origin {
            // Create our window on the same display that the launcher's window was on
            info!("Qt UI screen is at ({ox},{oy})");
            let mut count = 0;
            let displays = unsafe { SDL_GetDisplays(&mut count) };
            for i in 0..count.max(0) as usize {
                let id = unsafe { *displays.add(i) };
                let mut bounds = SDL_Rect::default();
                if !unsafe { SDL_GetDisplayBounds(id, &mut bounds) } {
                    warn!("SDL_GetDisplayBounds({}) failed: {}", id.0, get_sdl_error());
                } else if bounds.x == ox && bounds.y == oy {
                    info!("SDL found matching display {}", id.0);
                    display = id;
                    break;
                }
            }
            unsafe { SDL_free(displays.cast()) };
        }

        let mut usable = SDL_Rect::default();
        if !unsafe { SDL_GetDisplayUsableBounds(display, &mut usable) } {
            error!("SDL_GetDisplayUsableBounds() failed: {}", get_sdl_error());
            usable = SDL_Rect::default();
        }

        let driver = unsafe { SDL_GetCurrentVideoDriver().as_ref() }.map(|d| unsafe { CStr::from_ptr(d) });
        if driver != Some(c"cocoa") && driver != Some(c"wayland") {
            // The window size is in physical pixels, so we must adjust for DPI scaling ourselves
            let content_scale = unsafe { SDL_GetDisplayContentScale(display) };
            if content_scale > 0.0 {
                // Don't allow scaling below 50% to avoid bogus DPI EDID data
                let scale = (content_scale * 96.0).max(0.48) / 96.0;
                info!("DPI scaling factor: {scale:.02}");
                desired_width = (desired_width as f32 * scale).round() as i32 & !1;
                desired_height = (desired_height as f32 * scale).round() as i32 & !1;
            }
        }

        let (mut width, mut height) = (desired_width, desired_height);
        if usable.w != 0
            && display::has_display_usable_bounds()
            && desired_width <= (usable.w as f32 * 0.95) as i32
            && desired_height <= (usable.h as f32 * 0.95) as i32
        {
            // We fit pixel-perfect in the usable area, so don't scale at all
        } else if usable.w != 0 || unsafe { SDL_GetDisplayBounds(display, &mut usable) } {
            // Otherwise, use 80% of usable bounds and preserve aspect ratio
            let (mut dst_w, mut dst_h) = ((usable.w as f32 * 0.80) as i32 & !1, (usable.h as f32 * 0.80) as i32 & !1);
            let scaled_h = (dst_w as f32 * desired_height as f32 / desired_width as f32).ceil() as i32;
            let scaled_w = (dst_h as f32 * desired_width as f32 / desired_height as f32).ceil() as i32;
            if scaled_h > dst_h {
                dst_w = scaled_w;
            } else {
                dst_h = scaled_h;
            }
            // Only scale the size down, never up
            if desired_width >= dst_w || desired_height >= dst_h {
                (width, height) = (dst_w, dst_h);
            }
        }

        let centered = SDL_WINDOWPOS_CENTERED_DISPLAY(display);
        let (mut x, mut y) = (centered, centered);
        if let Some(app_window) = &self.config.app_window {
            // Desk mode: the SDL window is only the hidden key window
            let [sx, sy, ..] = app_window.screen.unwrap_or_default();
            (x, y, width, height) = (sx, sy, 64, 64);
        }
        if let Some(test_window) = self.config.test_window {
            [x, y, width, height] = test_window;
        }
        (x, y, width, height)
    }
}

// The Discord status goes away with the connection to it, when we exit
fn show_rich_presence(app_name: String) {
    use discord_rich_presence::activity::{Activity, Assets, Timestamps};
    use discord_rich_presence::{DiscordIpc, DiscordIpcClient};

    std::thread::spawn(move || {
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let activity = Activity::new()
            .state(format!("Streaming {app_name}"))
            .timestamps(Timestamps::new().start(start))
            .assets(Assets::new().large_image("icon"));
        let mut client = DiscordIpcClient::new("594668102021677159");
        match client.connect().and_then(|_| client.set_activity(activity)) {
            Ok(_) => loop {
                std::thread::park();
            },
            Err(e) => info!("Discord isn't available: {e}"),
        }
    });
}

unsafe extern "C" fn end_stream_timer(_: *mut c_void, _: SDL_TimerID, _: u32) -> u32 {
    request_quit();
    0
}

unsafe extern "C" fn send_test_input_timer(_: *mut c_void, _: SDL_TimerID, interval: u32) -> u32 {
    static MOVED_LEFT: AtomicBool = AtomicBool::new(false);
    let dx = if MOVED_LEFT.fetch_xor(true, Ordering::Relaxed) { 40 } else { -40 };
    let t_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    LiSendMouseMoveEvent(dx, 0);
    emit(Event::TestInput { t_ms });
    interval
}

fn create_listener_callbacks() -> ConnectionListenerCallbacks {
    let mut callbacks: ConnectionListenerCallbacks = unsafe { std::mem::zeroed() };
    unsafe { LiInitializeConnectionCallbacks(&mut callbacks) };
    callbacks.stage_starting = Some(on_stage_starting);
    callbacks.stage_failed = Some(on_stage_failed);
    callbacks.connection_terminated = Some(on_connection_terminated);
    callbacks.log_message = Some(log_connection_message);
    callbacks.connection_status_update = Some(on_connection_status_update);
    callbacks.rumble = Some(gamepad::on_rumble);
    callbacks.rumble_triggers = Some(gamepad::on_rumble_triggers);
    callbacks.set_motion_event_state = Some(gamepad::on_set_motion_event_state);
    callbacks.set_controller_led = Some(gamepad::on_set_controller_led);
    callbacks.set_adaptive_triggers = Some(gamepad::on_set_adaptive_triggers);
    callbacks.host_cursor = Some(crate::input::on_host_cursor);
    callbacks.set_hdr_mode = Some(decode::set_hdr_mode);
    callbacks
}

fn get_stage_name(stage: c_int) -> String {
    unsafe { CStr::from_ptr(LiGetStageName(stage)) }.to_string_lossy().into_owned()
}

fn test_client_connectivity(port_flags: u32) {
    let result = unsafe { LiTestClientConnectivity(c"qt.conntest.moonlight-stream.org".as_ptr(), 443, port_flags) };
    PORT_TEST_RESULT.store(result as i32, Ordering::Relaxed);
}

fn stringify_port_flags(port_flags: u32) -> String {
    let mut ports = [0 as c_char; 128];
    unsafe { LiStringifyPortFlags(port_flags, c", ".as_ptr(), ports.as_mut_ptr(), ports.len() as c_int) };
    unsafe { CStr::from_ptr(ports.as_ptr()) }.to_string_lossy().into_owned()
}

unsafe extern "C" fn on_stage_starting(stage: c_int) {
    emit(Event::StageStarting { stage: get_stage_name(stage) });
}

unsafe extern "C" fn on_stage_failed(stage: c_int, error_code: c_int) {
    let port_flags = LiGetPortFlagsFromStage(stage);
    test_client_connectivity(port_flags);
    emit(Event::StageFailed { stage: get_stage_name(stage), error_code, failing_ports: stringify_port_flags(port_flags) });
}

unsafe extern "C" fn on_connection_terminated(error_code: c_int) {
    let host_reported = matches!(
        error_code,
        ML_ERROR_GRACEFUL_TERMINATION | ML_ERROR_UNEXPECTED_EARLY_TERMINATION | ML_ERROR_PROTECTED_CONTENT | ML_ERROR_FRAME_CONVERSION
    );
    if !host_reported && WATCH_NETWORK_PATH.load(Ordering::Relaxed) && network::reconnect_if_network_path_changed() {
        return;
    }
    let port_flags = LiGetPortFlagsFromTerminationErrorCode(error_code);
    test_client_connectivity(port_flags);

    // Display the termination dialog if this was not intended
    let text = match error_code {
        ML_ERROR_GRACEFUL_TERMINATION => None,
        ML_ERROR_NO_VIDEO_TRAFFIC => Some(format!(
            "No video received from host.\n\nCheck your firewall and port forwarding rules for port(s): {}",
            stringify_port_flags(port_flags)
        )),
        ML_ERROR_NO_VIDEO_FRAME => Some(
            "Your network connection isn't performing well. Reduce your video bitrate setting or try a faster connection.".into(),
        ),
        ML_ERROR_PROTECTED_CONTENT | ML_ERROR_UNEXPECTED_EARLY_TERMINATION => Some(
            "Something went wrong on your host PC when starting the stream.\n\nMake sure you don't have any DRM-protected content open on your host PC. You can also try restarting your host PC.".into(),
        ),
        ML_ERROR_FRAME_CONVERSION => Some(
            "The host PC reported a fatal video encoding error.\n\nTry disabling HDR mode, changing the streaming resolution, or changing your host PC's display resolution.".into(),
        ),
        _ => {
            // We'll assume large errors are hex values
            let code = if error_code.unsigned_abs() > 1000 {
                let sign = if error_code < 0 { "-" } else { "" };
                format!("{sign}{:0>width$x}", error_code.unsigned_abs(), width = 8 - sign.len())
            } else {
                error_code.to_string()
            };
            Some(format!("Connection terminated\n\nError code: {code}"))
        }
    };
    if let Some(text) = text {
        UNEXPECTED_TERMINATION.store(true, Ordering::Relaxed);
        emit(Event::LaunchError { text });
    }
    error!("Connection terminated: {error_code}");
    request_quit();
}

unsafe extern "C" fn log_connection_message(format: *const c_char, args: ...) {
    unsafe extern "C" {
        fn vsnprintf(buffer: *mut c_char, size: usize, format: *const c_char, args: VaList) -> c_int;
    }
    let mut text = [0 as c_char; 4096];
    unsafe { vsnprintf(text.as_mut_ptr(), text.len(), format, args) };
    let text = unsafe { CStr::from_ptr(text.as_ptr()) }.to_string_lossy();
    info!("{}", text.strip_suffix('\n').unwrap_or(&text));
}

unsafe extern "C" fn on_connection_status_update(status: c_int) {
    info!("Connection status update: {status}");
    // Don't display the overlay if mouse emulation is already using it
    if !CONNECTION_WARNINGS.load(Ordering::Relaxed) || gamepad::is_mouse_emulation_active() {
        return;
    }
    match status {
        CONN_STATUS_POOR => crate::overlay::show_status_update(Some(if STREAM_BITRATE.load(Ordering::Relaxed) > 5000 {
            "Slow connection to PC\nReduce your bitrate"
        } else {
            "Poor connection to PC"
        })),
        CONN_STATUS_OKAY => crate::overlay::show_status_update(None),
        _ => {}
    }
}
