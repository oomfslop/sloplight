use std::ffi::{CStr, CString, VaList, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use moonlight_common::*;
use sdl3_sys::everything::*;

use crate::audio;
use crate::config::*;
use crate::contract::{self, Event, emit};
use crate::input::{Input, gamepad};
use crate::launch::{self, HttpError};
use crate::video::decode::{self, Availability};
use crate::video::present::Presenter;

#[repr(i32)]
pub enum UserEvent {
    FrameReady,
    /// data1: a `Box<serde_json::Map>`
    AppWindowCommand,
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
    stream_config: StreamConfiguration,
    formats: VideoFormats,
    warnings: Vec<String>,
    full_screen: bool,
    video_callbacks: DecoderRendererCallbacks,
    audio_callbacks: AudioRendererCallbacks,
    timers: Vec<SDL_TimerID>,
}

pub fn run(config: HelperConfig) {
    let mut session = Session {
        full_screen: config.settings.window_mode != WM_WINDOWED,
        config,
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
        decode::get_availability(self.config.settings.video_decoder_selection, video_format)
    }

    fn initialize(&mut self) -> bool {
        #[cfg(target_os = "macos")]
        if !wants_buggy_fullscreen() {
            // "Fullscreen" uses the macOS full-screen API (its own Space);
            // "Borderless" covers the screen on the current Space
            let spaces = if self.config.settings.window_mode == WM_FULLSCREEN { c"1" } else { c"0" };
            unsafe { SDL_SetHint(SDL_HINT_VIDEO_MAC_FULLSCREEN_SPACES, spaces.as_ptr()) };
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
            // HEVC remains for hosts without PyroWave (which this helper can't decode yet)
            VCC_FORCE_PYROWAVE => self.formats.remove_by_mask(!VIDEO_FORMAT_MASK_H265),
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
        let selection = self.config.settings.video_decoder_selection;
        let Some(capabilities) = decode::get_capabilities(selection, format) else {
            unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO) };
            return false;
        };
        self.video_callbacks = decode::create_callbacks(selection, capabilities);
        self.audio_callbacks = audio::create_callbacks();
        // Unmarked frames are presented as full range Rec. 601
        self.stream_config.color_space = COLORSPACE_REC_601;
        self.stream_config.color_range = COLOR_RANGE_FULL;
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
        let gamepad_mask = gamepad::get_attached_gamepad_mask(self.config.settings.multi_controller);
        CONNECTION_WARNINGS.store(self.config.settings.connection_warnings, Ordering::Relaxed);
        STREAM_BITRATE.store(self.stream_config.bitrate, Ordering::Relaxed);
        if self.config.app_window.is_some() {
            contract::start_stdin_command_reader();
        }
        #[cfg(unix)]
        watch_termination_signals();

        // macOS wants the main thread to keep handling window server events while we connect
        let connected = std::thread::scope(|scope| {
            let main = std::thread::current();
            let session = &mut self;
            let connection = std::thread::Builder::new()
                .name("Async Conn Start".into())
                .spawn_scoped(scope, move || {
                    let connected = session.connect(gamepad_mask);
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
            self.stream();
        }
        for timer in self.timers.drain(..) {
            unsafe { SDL_RemoveTimer(timer) };
        }
        decode::destroy_decoder();
        unsafe { SDL_QuitSubSystem(SDL_INIT_VIDEO | SDL_INIT_GAMEPAD | SDL_INIT_JOYSTICK) };

        // Only quit the running app if our session terminated gracefully
        let quit_app = !UNEXPECTED_TERMINATION.load(Ordering::Relaxed)
            && (self.config.settings.quit_app_after || QUIT_APP_REQUESTED.load(Ordering::Relaxed));
        let port_test_result = PORT_TEST_RESULT.load(Ordering::Relaxed);
        if quit_app {
            emit(Event::QuitStarting);
        } else {
            emit(Event::SessionFinished { port_test_result });
        }
        LiStopConnection();
        if quit_app {
            if let Err(e) = launch::quit_app(&self.config) {
                warn!("Quitting the app failed: {e}");
            }
            emit(Event::SessionFinished { port_test_result });
        }
    }

    fn connect(&mut self, gamepad_mask: i32) -> bool {
        // Always send SOPS to Sunshine because we may repurpose the option to control
        // whether the display mode is adjusted. GFE sets all settings to 720p60 if it
        // doesn't recognize the resolution, and the helper doesn't know GFE's modes.
        let sops = !self.config.host.is_nvidia_server_software;
        let session_url = match launch::launch_or_resume_app(&self.config, &self.stream_config, sops, gamepad_mask) {
            Ok(url) => url,
            Err(e @ HttpError::Status { .. }) => {
                emit(Event::LaunchError { text: format!("Host returned error: {e}") });
                return false;
            }
            Err(e) => {
                emit(Event::LaunchError { text: e.to_string() });
                return false;
            }
        };

        let (host, s) = (&self.config.host, &self.config.settings);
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

        let sc = &mut self.stream_config;
        if s.packet_size != 0 {
            // Override default packet size and remote streaming detection
            // NB: Using STREAM_CFG_AUTO will cap our packet size at 1024 for remote hosts.
            sc.streaming_remotely = STREAM_CFG_LOCAL;
            sc.packet_size = s.packet_size;
            warn!("Using custom packet size: {} bytes", s.packet_size);
        } else {
            // ponytail: no LAN/VPN reachability probe yet, moonlight-common decides from the address
            sc.packet_size = 1392;
            sc.streaming_remotely = STREAM_CFG_AUTO;
        }

        // If the user has chosen YUV444 without adjusting the bitrate but the host doesn't
        // support YUV444 streaming, use the default non-444 bitrate for the stream instead.
        if s.enable_yuv444
            && sc.supported_video_formats & VIDEO_FORMAT_MASK_YUV444 == 0
            && sc.bitrate == get_default_bitrate(sc.width, sc.height, sc.fps, true)
        {
            sc.bitrate = get_default_bitrate(sc.width, sc.height, sc.fps, false);
        }

        let mut listener = create_listener_callbacks();
        // LiStartConnection() fills unset callbacks in place
        let (mut video, mut audio) = (self.video_callbacks, self.audio_callbacks);
        let err = unsafe {
            LiStartConnection(&mut server_info, sc, &mut listener, &mut video, &mut audio, null_mut(), 0, null_mut(), 0)
        };
        if err != 0 {
            // The stage failure listener already reported why
            return false;
        }
        emit(Event::ConnectionStarted);
        self.start_test_timers();
        true
    }

    fn start_test_timers(&mut self) {
        let (max_ms, input_ms) = (self.config.max_duration_ms, self.config.test_input_period_ms);
        if max_ms > 0 {
            self.timers.push(unsafe { SDL_AddTimer(max_ms, Some(end_stream_timer), null_mut()) });
        }
        // End-to-end input test: send a relative mouse move every N ms and report
        // the wall-clock send time so a host-side probe can measure input latency.
        if input_ms > 0 {
            self.timers.push(unsafe { SDL_AddTimer(input_ms, Some(send_test_input_timer), null_mut()) });
        }
    }

    fn stream(&mut self) {
        let (x, y, width, height) = self.get_window_dimensions();
        info!("Initial window dimensions: {width}x{height}");
        let app_window = self.config.app_window.is_some();
        let mut flags = SDL_WINDOW_HIGH_PIXEL_DENSITY | SDL_WINDOW_RESIZABLE | SDL_WINDOW_HIDDEN;
        if self.config.test_window.is_some() {
            flags |= SDL_WINDOW_ALWAYS_ON_TOP;
        }
        if app_window {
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
        let window = unsafe { SDL_CreateWindow(title.as_ptr(), width, height, flags) };
        if window.is_null() {
            error!("SDL_CreateWindow() failed: {}", get_sdl_error());
            return;
        }
        unsafe {
            SDL_SetWindowPosition(window, x, y);
            SDL_ShowWindow(window);
        }

        let settings = &self.config.settings;
        let mut input = Input::new(&self.config, self.stream_config.width, self.stream_config.height, window);
        if self.full_screen {
            if wants_buggy_fullscreen() {
                // ponytail: exclusive (display mode) fullscreen not ported, borderless desktop fullscreen instead
                warn!("Exclusive fullscreen is not supported yet");
            }
            let spaces = unsafe { SDL_GetHint(SDL_HINT_VIDEO_MAC_FULLSCREEN_SPACES).as_ref() }
                .map_or("unset".into(), |h| unsafe { CStr::from_ptr(h) }.to_string_lossy());
            info!("Window mode: {} (macOS Spaces {spaces})", if settings.window_mode == WM_FULLSCREEN { "fullscreen" } else { "borderless" });
            unsafe { SDL_SetWindowFullscreen(window, true) };
        }
        // SDL keeps the screen awake unless asked otherwise
        if !settings.keep_awake {
            unsafe { SDL_EnableScreenSaver() };
        }

        // If the stream exceeds the display refresh rate (plus some slack),
        // forcefully disable V-sync to allow the stream to render faster
        // than the display.
        let display_hz = unsafe { SDL_GetCurrentDisplayMode(SDL_GetDisplayForWindow(window)).as_ref() }.map_or(60.0, |m| m.refresh_rate);
        let mut vsync = settings.enable_vsync;
        if display_hz + 5.0 < self.stream_config.fps as f32 {
            warn!("Disabling V-sync because refresh rate limit exceeded");
            vsync = false;
        }
        info!("V-sync {}", if vsync { "enabled" } else { "disabled" });

        if let Some(mut presenter) = Presenter::new(window, vsync) {
            // Avoid capturing the mouse initially for windowed relative mode.
            // We still capture in windowed absolute mode because it doesn't
            // constrain the motion of the cursor.
            if self.full_screen || settings.absolute_mouse_mode {
                input.set_capture_active(true);
            }
            // Now that we're about to stream, any quit is expected unless it
            // comes from the connection termination callback
            UNEXPECTED_TERMINATION.store(false, Ordering::Relaxed);
            self.run_event_loop(window, &mut input, &mut presenter);
        } else {
            emit(Event::LaunchError {
                text: "Unable to initialize video decoder. Please check your streaming settings and try again.".into(),
            });
        }

        input.set_capture_active(false);
        unsafe { SDL_EnableScreenSaver() };
        // Raise any keys that are still down
        input.raise_all_keys();
        drop(input);
        // The decoder logs the stream's stats when it goes away
        decode::destroy_decoder();
        unsafe { SDL_DestroyWindow(window) };
    }

    fn run_event_loop(&mut self, window: *mut SDL_Window, input: &mut Input, presenter: &mut Presenter) {
        let settings = &self.config.settings;
        let app_window = self.config.app_window.is_some();
        let mut event: SDL_Event = unsafe { std::mem::zeroed() };
        loop {
            if !unsafe { SDL_WaitEventTimeout(&mut event, 1000) } {
                continue;
            }
            match SDL_EventType(unsafe { event.r#type }) {
                SDL_EVENT_QUIT => {
                    info!("Quit event received");
                    return;
                }
                SDL_EVENT_USER => match unsafe { event.user.code } {
                    c if c == UserEvent::FrameReady as i32 => {
                        if let Some(frame) = decode::take_frame() {
                            presenter.render(frame);
                        }
                    }
                    c if c == UserEvent::AppWindowCommand as i32 => {
                        let cmd = unsafe { Box::from_raw(event.user.data1.cast::<serde_json::Map<String, serde_json::Value>>()) };
                        crate::app_window::handle_command(&cmd);
                    }
                    c if c == UserEvent::ToggleFullscreen as i32 => unsafe {
                        SDL_SetWindowFullscreen(window, SDL_GetWindowFlags(window) & SDL_WINDOW_FULLSCREEN == 0);
                        input.update_window_grabs();
                    },
                    c if c == UserEvent::Input as i32 => {
                        input.handle_input_event(*unsafe { Box::from_raw(event.user.data1.cast()) });
                    }
                    _ => {}
                },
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
        }
    }

    fn get_window_dimensions(&self) -> (c_int, c_int, c_int, c_int) {
        let (desired_width, desired_height) = (self.stream_config.width, self.stream_config.height);
        let mut display = unsafe { SDL_GetPrimaryDisplay() };
        if let Some([ox, oy]) = self.config.display_origin {
            info!("Qt UI screen is at ({ox},{oy})");
            let mut count = 0;
            let displays = unsafe { SDL_GetDisplays(&mut count) };
            for i in 0..count.max(0) as usize {
                let id = unsafe { *displays.add(i) };
                let mut bounds = SDL_Rect { x: 0, y: 0, w: 0, h: 0 };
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

        let mut usable = SDL_Rect { x: 0, y: 0, w: 0, h: 0 };
        if !unsafe { SDL_GetDisplayUsableBounds(display, &mut usable) } {
            error!("SDL_GetDisplayUsableBounds() failed: {}", get_sdl_error());
            usable = SDL_Rect { x: 0, y: 0, w: 0, h: 0 };
        }

        let (mut width, mut height) = (desired_width, desired_height);
        if usable.w != 0 && desired_width <= (usable.w as f32 * 0.95) as i32 && desired_height <= (usable.h as f32 * 0.95) as i32 {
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
    // ponytail: no reconnect when the network path changes (network_path_changed is never sent yet)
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
